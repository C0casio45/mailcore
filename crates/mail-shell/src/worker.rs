//! Le pont entre l'interface et le service : **des messages typés, jamais d'attente**.
//!
//! ## La règle qu'il fait respecter
//!
//! `CLAUDE.md`, règle 3 : *l'UI ne bloque jamais sur le réseau ou sur un import*. En mode
//! embarqué il n'y a pas de réseau, mais il y a un verrou sur la boîte mail, des lectures de
//! blobs, une décompression zstd et un parse MIME — 4,31 ms pour ouvrir un message HTML,
//! mesuré. À 60 fps une image dure 16,7 ms : une lecture inline passerait la plupart du temps,
//! et ferait tomber une image de temps en temps. « De temps en temps » n'est pas un régime
//! acceptable pour un critère qui dit *constant*. En mode distant, il y a un réseau, et la
//! question ne se pose même pas.
//!
//! Donc : l'interface **demande** et continue de dessiner ce qu'elle a. Un fil répond quand il
//! a fini, et réveille l'interface.
//!
//! ## Aucune logique n'est réimplémentée
//!
//! Les deux dos parlent le **même contrat** : `mailapi`. En embarqué, le fil appelle
//! [`maild::api::jsonrpc::Api::handle_message`] — la fonction que le démon sert sur HTTP et sur
//! stdio, celle que la page de la coquille Tauri appelle par IPC. En distant, il appelle
//! `mailapi::client`, comme la CLI. Pagination par curseur, politique d'images distantes,
//! bornes de recherche, registre des tâches de fond : tout est déjà écrit et déjà testé.
//!
//! Le prix, en embarqué, est un aller-retour de sérialisation en mémoire — quelques dizaines de
//! microsecondes pour une page de cent lignes, trois ordres de grandeur sous la lecture SQLite
//! qu'elle transporte. En échange, les types de `mailapi::dto` sont relus par le même code Rust
//! qui les écrit : un champ renommé casse à la compilation.
//!
//! ## Deux dos, un seul contrat
//!
//! | Mode | Transport | Jeton |
//! |---|---|---|
//! | **embarqué** (défaut) | appel en fonction, dans le processus | aucun |
//! | **distant** (`--daemon`) | HTTP vers un démon déjà en place | trousseau du système |
//!
//! Le premier est le mode d'une application de bureau : rien n'écoute, donc il n'y a pas de
//! canal à authentifier. Le second est le **déploiement de référence** de
//! `docs/ARCHITECTURE.md` — démon sur une machine dédiée, client ailleurs — et c'est le seul
//! dans lequel le critère 9 a un sens, puisqu'il faut un service à couper.
//!
//! Le reste de la coquille ignore lequel est actif : [`Link::call`] est le seul endroit qui
//! connaisse la différence. C'est ce qui rend le choix réversible.
//!
//! Le jeton vient de `mailapi::token`, donc du trousseau du système (`docs/PRIVACY.md` §7), et
//! `mailapi::client` refuse de l'envoyer à une adresse non locale. Pour un démon au bout du
//! réseau, il faut un tunnel chiffré et viser `127.0.0.1` — c'est le déploiement que
//! `docs/ARCHITECTURE.md` recommande de toute façon.
//!
//! ## Deux fils, et c'est nécessaire
//!
//! `store.wait` ne répond pas avant que la révision du store change — c'est l'abonnement aux
//! changements. Le démon **sonde** le store toutes les 250 ms pour le savoir : un
//! `PRAGMA data_version` et un `stat`, donc peu, mais pas rien. Ce qui est vrai côté client,
//! c'est qu'un client au repos n'envoie rien. Sur un fil unique, cet appel bloquerait tout le
//! reste : trente secondes sans pouvoir ouvrir un message.
//!
//! L'abonnement a donc son propre fil, et il est **autonome** : l'interface ne le demande pas,
//! elle reçoit un changement quand quelque chose a bougé. C'est aussi lui qui découvre qu'un
//! démon distant est tombé, sans que l'utilisateur ait à cliquer.
//!
//! ## Le réveil de l'interface
//!
//! egui ne redessine que sur événement. Une réponse qui arrive dans un canal n'est pas un
//! événement : sans `request_repaint`, elle attendrait le prochain mouvement de souris. Les
//! fils gardent donc une poignée sur le contexte, posée une fois l'interface créée.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, OnceLock};

use mailapi::dispatch::Sort;
use mailapi::dto;
use mailapi::souvenir::{Params, Recollected};
use mailcore::store::blobs::BlobStore as _;
use serde_json::{Value, json};

use crate::fetching::{Fetched, Fetcher, Order, Origin, downloads_dir};

/// Le « dossier » qui réunit toutes les boîtes de réception. Jamais un numéro de dossier : SQLite les
/// compte à partir de un.
pub const HOME: i64 = -1;

/// Combien de boîtes de réception il y a.
pub fn inboxes(folders: &[dto::Folder]) -> usize {
    folders.iter().filter(|it| it.kind == "inbox").count()
}

/// La méthode et les paramètres d'une page.
fn page_call(folder: i64, after: Option<&str>, limit: u32) -> (&'static str, Value) {
    let mut params = json!({"limit": limit});
    if let Some(after) = after {
        params["after"] = json!(after);
    }
    if folder == HOME {
        return (mailapi::method::MESSAGES_INBOX, params);
    }
    params["folder"] = json!(folder);
    (mailapi::method::MESSAGES_PAGE, params)
}

/// Ce que l'interface sait demander.
///
/// Un cas par méthode utilisée, et pas de variante fourre-tout : le compilateur doit pouvoir
/// dire qu'une réponse est traitée.
#[derive(Debug, Clone)]
pub enum Request {
    /// Le premier écran, en **un seul aller-retour** : les dossiers, et la première page du
    /// dossier à ouvrir.
    ///
    /// ## Pourquoi cette demande existe
    ///
    /// En deux demandes séparées, la page ne peut partir qu'une fois la liste des dossiers
    /// absorbée par l'interface — donc à l'image suivante, et la page arrive à celle d'après.
    /// Mesuré : **130 ms entre la première image et la première ligne**, sur un écran à 32 Hz,
    /// pour 22 ms de travail réel. Quatre images d'attente pour rien.
    ///
    /// Le choix du dossier — la boîte de réception, à défaut le premier — est une politique de
    /// présentation, et elle est ici assumée : c'est le prix d'un premier écran qui arrive avec
    /// son contenu. C'est le même arbitrage que `server.hello`, qui répond en une fois à tout
    /// ce qu'un client doit savoir.
    Bootstrap { limit: u32 },
    /// Se présenter et vérifier la version du contrat.
    Hello,
    /// La liste des dossiers et leurs compteurs.
    Folders,
    /// Une page de lignes. `after` est le curseur opaque rendu par la page précédente.
    Page {
        folder: i64,
        after: Option<String>,
        limit: u32,
    },
    /// Le service sait-il maintenant réunir les boîtes ? Rend [`Reply::HomeKnown`] ou
    /// [`Reply::HomeUnknown`], et ne touche pas à la liste affichée.
    JoinedInbox,
    /// Ouvrir un message. `remote_images` n'est vrai que si l'utilisateur l'a demandé.
    ///
    /// `ask` : le numéro de la demande, rendu par **toutes** ses réponses. Il ne va pas au service.
    /// L'identifiant ne suffit pas : on redemande le même message, et un absent n'en rend aucun.
    Open {
        id: i64,
        remote_images: bool,
        ask: u64,
    },
    /// Le fil de discussion d'un message.
    Thread { id: i64 },
    /// Une recherche. Un service ancien ignore ce qu'il ne connaît pas : la réponse se vérifie.
    Search(Box<Params>),
    /// Les profils que l'opérateur autorise à importer.
    Sources,
    /// Mettre un import en file. Un rang dans `Sources`, jamais un chemin.
    StartImport { source: usize },
    /// Reconstruire l'index plein texte.
    StartIndex,
    /// Moissonner un compte. Une tâche de fond du service, comme l'import.
    StartSync { account: i64 },
    /// Les comptes, et lesquels peuvent envoyer.
    Accounts,
    /// Marquer un message lu dans un dossier.
    ///
    /// Séparé de `Open` exprès : **lire n'est pas marquer**. Le service sert aussi des
    /// modèles, et un modèle qui parcourt une boîte marquerait tout comme lu au passage.
    MarkRead { id: i64, folder: i64 },
    /// Marquer un message non lu dans un dossier. Un geste explicite, jamais un effet de bord.
    MarkUnread { id: i64, folder: i64 },
    /// Trancher le doute sur un message de la file. `resend` ou `accept`.
    Decide { id: i64, decision: &'static str },
    /// Renvoyer un envoi **échoué**, tel quel.
    ///
    /// Distinct de `Decide` : un envoi échoué a été refusé, donc le serveur n'a rien pris,
    /// donc le renvoi ne peut pas faire de doublon. Voir `outbox.retry`.
    Retry { id: i64 },
    /// Corriger ou jeter un envoi **refusé**.
    Refused(crate::refused::Ask),
    /// Annuler un envoi **pas encore parti**.
    ///
    /// Distinct des deux autres : elle ne sort que de `queued`. Voir `outbox.cancel`.
    Cancel { id: i64 },
    /// Ranger un fichier dans le magasin, pour le joindre.
    ///
    /// Le chemin ne quitte pas ce processus : voir `Link::stage`.
    Attach {
        path: camino::Utf8PathBuf,
        /// La fenêtre qui l'attend : voir `crate::drafting`.
        window: u64,
    },
    /// Compléter un début de destinataire.
    ///
    /// Une demande **par frappe**, ce qui n'est pas un abus : le critère 4 la mesure à moins
    /// de 16,7 ms, et le fil du service est sériel — une frappe en retard est jetée par le
    /// jeton, pas mise en file.
    Complete { prefix: String, token: u64 },
    /// La file d'envoi, états compris.
    Outbox,
    /// Mettre un message dans la file d'envoi.
    ///
    /// **Ne l'envoie pas** : le démon écrit la ligne et réveille son facteur. L'interface ne
    /// bloque donc jamais sur une poignée de main TLS — règle 3 du `CLAUDE.md` — et le message
    /// survit à la fermeture de la fenêtre.
    Send(Box<Compose>),
    /// La signature d'un compte.
    Signature { account: i64 },
    /// Enregistrer, ou effacer, la signature d'un compte.
    ///
    /// **Une écriture demandée par un clic**, comme `Send` : le document part tel qu'il est à
    /// l'écran, et le démon rend ce qu'il a rangé.
    SetSignature {
        account: i64,
        signature: Option<mailhtml::rich::Document>,
    },
    /// Ranger une pièce jointe d'un message reçu dans le magasin, pour la joindre ailleurs.
    ///
    /// **Un rang dans la liste que le service a rendue, jamais un chemin.** C'est ce qui
    /// permet de transférer un message avec ses pièces sans donner à personne la lecture d'un
    /// fichier arbitraire.
    StagePart { id: i64, part: usize, window: u64 },
    /// Lire une pièce jointe reçue, pour la montrer ou l'enregistrer.
    ///
    /// **Servie à part**, dans les deux modes : ni les ouvertures ni les recherches ne l'attendent.
    /// La réponse arrive par [`Worker::fetched`], jamais par [`Worker::drain`].
    FetchPart(Order),
    /// Renoncer à une pièce en route, ou — `None` — à tout ce qu'un message quitté attendait
    /// encore, sauf ses enregistrements.
    CancelPart { id: i64, part: Option<usize> },
    /// Un geste sur des messages — ranger, annuler — ou les déplacements à montrer.
    Moves(crate::filing::Ask),
    /// Les brouillons connus.
    ///
    /// `opening` : celui qu'on veut rouvrir. Il revient avec la réponse, qui est la première à savoir
    /// ce que les enregistrements demandés avant elle ont écrit.
    Drafts { opening: Option<i64> },
    /// Enregistrer un brouillon, ou mettre à jour celui qu'il porte.
    ///
    /// **Rien n'est validé** : c'est ce qui était à l'écran, adresse à moitié tapée comprise.
    /// Un brouillon vide n'est pas enregistré, et efface celui qu'il remplaçait.
    SaveDraft(Box<Compose>),
    /// Jeter un brouillon. **Décision de l'utilisateur.**
    DeleteDraft { id: i64 },
    /// Les tâches de fond en cours et récentes.
    Jobs,
    /// Où en est la recherche par le sens, hors de toute recherche — `semantic.status`.
    SemanticStatus,
    /// La source d'un message : les octets tels qu'ils sont.
    ///
    /// Demandée **à l'ouverture de la fenêtre**, jamais avec le message : elle pèse la taille du
    /// message, et l'immense majorité des ouvertures ne la regarde pas.
    Source { of: SourceOf },
    /// Les comptes **avec leur serveur et leur trousseau**, pour la page de paramètres.
    ///
    /// Distincte de [`Request::Accounts`], qui passe par `accounts.list` et ne rend ni hôte ni
    /// port — critère 7 de `docs/PHASE-3.md`. Celle-ci lit le store directement, et n'existe
    /// qu'en mode embarqué. Voir `crate::settings`.
    AccountsDetail,
    /// Les adresses que Thunderbird connaît sur cet ordinateur. **Demandé par un clic** sur
    /// « Ajouter un compte ».
    KnownAccounts,
    /// Déclarer, ou redéclarer, un compte. **Décision de l'utilisateur**, et elle écrit un
    /// secret : servie localement, jamais par l'API.
    DeclareAccount(Box<crate::settings::AccountForm>),
    /// Écrire le serveur de soumission d'un compte. **Décision de l'utilisateur.**
    SetSubmission(Box<crate::settings::SubmissionForm>),
    /// Oublier le secret d'un compte et mettre sa synchronisation en pause.
    ForgetAccount { id: i64 },
    /// Les filtres d'un compte — `filters.list`.
    Filters { account: i64 },
    /// Enregistrer un filtre. **Un clic** : le formulaire part tel qu'il est à l'écran, et le
    /// démon rend ce qu'il a rangé, ou son refus.
    SaveFilter(Box<crate::filters::Form>),
    /// Supprimer un filtre. **Un clic confirmé.**
    DeleteFilter { account: i64, id: i64 },
    /// Le nouvel ordre complet des filtres d'un compte.
    ReorderFilters { account: i64, ids: Vec<i64> },
    /// Appliquer un filtre à la boîte de réception : à blanc d'abord, pour le nombre.
    ApplyFilter { id: i64, dry_run: bool },
    /// Dérouler un consentement OAuth2 et ranger les jetons.
    ///
    /// **La seule demande qui ne répond pas sur le fil du service.** Elle attend qu'un humain
    /// revienne de son navigateur — jusqu'à cinq minutes, `mailauth::consent::CONSENT_TIMEOUT`
    /// — et la servir en ligne mettrait toute la boîte mail en file d'attente derrière : plus
    /// de page, plus de message ouvert, plus rien, pendant ce temps. Elle part donc sur son
    /// propre fil. Voir `spawn_consent`.
    Consent(Box<crate::settings::ConsentForm>),
}

/// Ce dont on veut la source.
///
/// Deux espaces d'identifiants distincts : un message d'index et une ligne de file ne se
/// confondent pas, et un seul champ `id` ferait lire le mauvais message à qui se tromperait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceOf {
    /// Un message reçu.
    Message(i64),
    /// Une ligne de la file d'envoi — **ce que nous avons composé**.
    Outgoing(i64),
}

/// Ce que la fenêtre de rédaction a rassemblé.
///
/// ## Les adresses sont des chaînes, séparées ici
///
/// L'utilisateur tape « jean@x.fr, marie@y.fr » dans un champ. Le découpage a lieu dans
/// [`Compose::recipients`], et **la validation a lieu chez le démon** : c'est lui qui refuse une
/// adresse qui porte un retour à la ligne, parce que c'est lui qui écrit la commande SMTP. Une
/// validation côté interface serait une deuxième copie de la règle, donc une divergence
/// possible — et du mauvais côté, puisque le démon sert aussi d'autres clients.
///
/// Ce que l'interface fait, elle, c'est **montrer** le refus. Voir `Shell::compose_panel`.
#[derive(Debug, Clone)]
pub struct Compose {
    /// Le compte qui envoie.
    pub account: i64,
    /// Les destinataires visibles, tels que tapés : séparés par des virgules ou des
    /// points-virgules.
    pub to: String,
    /// En copie, visibles.
    pub cc: String,
    /// En copie **cachée**.
    pub bcc: String,
    /// Le sujet.
    pub subject: String,
    /// Le corps, en texte brut.
    pub text: String,
    /// Le `Message-ID` auquel on répond, pour une réponse.
    pub in_reply_to: Option<String>,
    /// La chaîne des `Message-ID` du fil.
    pub references: Vec<String>,
    /// Les pièces jointes déjà rangées dans le magasin de blobs.
    ///
    /// Elles y sont mises par `Request::Attach` **avant** d'arriver ici : le brouillon ne
    /// porte que des hachages, jamais des chemins.
    pub attachments: Vec<dto::Attached>,
    /// Joindre la signature du compte à ce message.
    ///
    /// ## L'interface demande, elle ne compose pas
    ///
    /// C'est le démon qui ajoute la signature au corps, par `Draft::sign_with` — la même
    /// fonction que `mail send --signature`. La coquille pourrait la coller elle-même dans
    /// `text` : ce serait une deuxième implémentation de « comment une signature rejoint un
    /// message », et c'est exactement le genre de doublon qui envoie à quelqu'un une signature
    /// en double.
    ///
    /// Ce que la coquille fait, elle, c'est la **montrer** avant l'envoi : voir
    /// `Shell::compose_form`. `docs/PHASE-3.md` demande que rien de ce qu'on ajoute au message
    /// ne soit invisible, et la case à cocher est ce qui rend l'ajout refusable.
    pub sign: bool,
    /// L'identifiant du brouillon dont ce formulaire vient, ou qu'il a déjà produit.
    ///
    /// ## Pourquoi le formulaire porte cet identifiant
    ///
    /// Sans lui, chaque enregistrement créerait une ligne : fermer une fenêtre après trois
    /// enregistrements laisserait trois brouillons du même message. Il est posé par la réponse
    /// du service au premier enregistrement, et renvoyé aux suivants.
    ///
    /// `None` pour une fenêtre qui n'a jamais été enregistrée.
    pub draft: Option<i64>,
    /// Le numéro de la fenêtre, pour que les réponses du service la retrouvent — elle et pas une
    /// autre. Ne quitte pas la coquille. Voir `crate::drafting`.
    pub window: u64,
    /// Ce que l'utilisateur doit savoir avant d'envoyer, dit dans la fenêtre. Ne part pas.
    pub notice: Option<String>,
    /// Les pièces demandées et jamais arrivées, avec leur raison. **Tant qu'il y en a, il ne part
    /// pas** : c'est à l'utilisateur de dire qu'il s'en passe.
    pub missing: Vec<String>,
    /// Le message sous lequel il s'écrit, pour une réponse. Ne quitte pas la coquille.
    pub under: Option<i64>,
}

impl Default for Compose {
    /// Tout est vide, **sauf** la signature qui est jointe.
    ///
    /// `Default` est écrit à la main pour ce seul champ : une signature qu'on a pris la peine de
    /// composer sert à être envoyée, et un défaut à faux la ferait oublier à chaque message
    /// jusqu'à ce que quelqu'un remarque son absence. La case reste décochable, message par
    /// message.
    fn default() -> Self {
        Self {
            account: 0,
            to: String::new(),
            cc: String::new(),
            bcc: String::new(),
            subject: String::new(),
            text: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            sign: true,
            draft: None,
            window: 0,
            notice: None,
            missing: Vec::new(),
            under: None,
        }
    }
}

impl Compose {
    /// Découpe un champ d'adresses.
    ///
    /// Sur la virgule **et** le point-virgule : Outlook sépare au point-virgule, et un
    /// utilisateur qui copie une liste depuis un autre client la collera telle quelle. Les
    /// vides sont jetés — une virgule finale est une frappe ordinaire, pas une erreur à
    /// signaler.
    #[must_use]
    pub fn recipients(field: &str) -> Vec<String> {
        // L'adresse seule : un démon d'avant refuse tout ce qui porte un nom. Sauf avec un
        // caractère de contrôle : en extraire une adresse enverrait à quelqu'un un champ que le
        // démon aurait refusé.
        mailcore::addresses::split(field)
            .into_iter()
            .map(|it| {
                let it = it.trim();
                if it.contains(char::is_control) {
                    it.to_owned()
                } else {
                    mailcore::addresses::one(it).1
                }
            })
            .collect()
    }

    /// Rien n'a été écrit ici, et rien n'en est rangé : la fermer ne perd rien.
    #[must_use]
    pub fn is_untouched(&self) -> bool {
        self.draft.is_none()
            && self.attachments.is_empty()
            && [&self.to, &self.cc, &self.bcc, &self.subject, &self.text]
                .iter()
                .all(|it| it.trim().is_empty())
    }

    /// Le même message, à ce que la coquille en retient près.
    #[must_use]
    pub fn says_the_same(&self, other: &Self) -> bool {
        let of = |it: &Self| {
            let files: Vec<String> = it.attachments.iter().map(|it| it.blob.clone()).collect();
            let fields = [&it.to, &it.cc, &it.bcc, &it.subject, &it.text].map(Clone::clone);
            (it.account, it.window, it.sign, fields, files)
        };
        of(self) == of(other)
    }

    /// Vrai s'il y a de quoi tenter un envoi.
    ///
    /// **Le sujet et le corps peuvent être vides** : un message sans sujet est un message
    /// valide, et l'interdire serait une politesse imposée. Un destinataire, en revanche, est
    /// ce sans quoi il n'y a rien à faire — et le refuser ici évite un aller-retour dont on
    /// connaît déjà l'issue.
    #[must_use]
    pub fn is_sendable(&self) -> bool {
        !Self::recipients(&self.to).is_empty()
            || !Self::recipients(&self.cc).is_empty()
            || !Self::recipients(&self.bcc).is_empty()
    }
}

/// Ce qu'un fil rend.
#[derive(Debug)]
pub enum Reply {
    /// Le premier écran : les dossiers, le dossier ouvert, et sa première page.
    Bootstrap {
        folders: Vec<dto::Folder>,
        folder: i64,
        page: Box<dto::Page>,
    },
    Hello(dto::Hello),
    Folders(Vec<dto::Folder>),
    /// La page, avec le dossier **et le curseur** de la demande.
    ///
    /// ## Pourquoi le curseur revient avec la réponse
    ///
    /// Le dossier seul ne suffit pas, et le cas a été trouvé en relecture le 2026-09-03 : une
    /// page `after=c1` en vol, un `Changed` qui recharge **le même** dossier, et la page en
    /// retard arrive avec le bon numéro de dossier. Elle est alors concaténée à une liste
    /// repartie de zéro : la liste commence à la centième ligne, les quatre-vingt-dix-neuf
    /// premières manquent, et le curseur enchaîne à partir de là.
    ///
    /// Ce n'est pas théorique : un import émet un `Changed` à chaque lot de 5 000 messages, soit
    /// une quinzaine de fois sur le corpus réel.
    ///
    /// Avec le curseur, l'interface reconnaît sa demande : une page dont le curseur ne
    /// correspond pas à celui qu'elle attend est jetée.
    Page {
        folder: i64,
        after: Option<String>,
        page: Box<dto::Page>,
    },
    /// Le message demandé, ou `None` : il n'existe plus.
    Open {
        ask: u64,
        found: Box<Option<Opened>>,
    },
    /// Un message n'a pas pu être ouvert. À part de [`Reply::Failed`], pour porter le numéro.
    OpenFailed {
        ask: u64,
        message: String,
        transport: bool,
    },
    /// Le fil de discussion d'un message.
    ///
    /// `of` : le message dont c'est le fil. On a pu en ouvrir un autre depuis.
    Thread {
        of: i64,
        thread: Box<dto::Thread>,
    },
    ///
    /// `asked` : ce qui a été demandé, et non ce que le champ contient maintenant.
    Search {
        asked: Box<Params>,
        results: Box<Recollected>,
    },
    /// La suite d'une recherche n'est pas venue. `transport` faux : le service l'a refusée, et ne garde
    /// sans doute plus cette liste.
    MoreLost {
        asked: Box<Params>,
        message: String,
        transport: bool,
    },
    Sources(Vec<dto::Source>),
    Jobs(Vec<dto::Job>),
    /// `None` : le service ne propose pas la recherche par le sens.
    SemanticStatus(Option<Box<dto::Semantic>>),
    Accounts(Vec<dto::Account>),
    /// Un fichier est rangé dans le magasin, prêt à être joint **à cette fenêtre**.
    Attached {
        window: u64,
        attached: Box<dto::Attached>,
    },
    /// Une pièce demandée par cette fenêtre n'a pas pu être rangée.
    ///
    /// À part de [`Reply::Failed`] : la fenêtre n'envoie rien tant qu'elle attend une pièce, donc un
    /// échec qui ne dirait pas à qui il appartient la bloquerait.
    AttachFailed {
        window: u64,
        message: String,
        transport: bool,
    },
    /// Les propositions, **avec le jeton de la demande**.
    ///
    /// Le jeton est ce qui évite d'afficher les propositions d'une frappe dépassée : le fil
    /// est sériel, donc une réponse peut arriver après que l'utilisateur a tapé une lettre de
    /// plus. Sans lui, la liste clignoterait entre deux états. C'est la même leçon que le
    /// curseur de `Reply::Page`, apprise à la phase 1.
    Complete {
        token: u64,
        found: Vec<dto::Suggestion>,
    },
    Outbox(Vec<dto::Outgoing>),
    /// La source d'un message, **avec ce dont elle est la source**.
    ///
    /// L'origine revient avec la réponse pour la même raison que le curseur de [`Reply::Page`] :
    /// la fenêtre peut avoir changé de cible pendant l'appel, et afficher les octets d'un autre
    /// message sous un titre qui en nomme un est exactement ce qu'une vue de vérification ne
    /// peut pas se permettre.
    Source {
        of: SourceOf,
        found: Box<Option<dto::MessageSource>>,
    },
    /// Les comptes avec leur serveur, pour la page de paramètres.
    AccountsDetail(Vec<crate::settings::AccountDetail>),
    /// Ce que Thunderbird connaît, prêt à remplir le formulaire. Aucun secret.
    KnownAccounts(Vec<crate::settings::Known>),
    /// L'URL de consentement, dès qu'elle est connue.
    ///
    /// Envoyée **avant** l'attente, et c'est le point : l'ouverture du navigateur peut échouer,
    /// et l'adresse est alors le seul moyen de finir. La même raison qui la fait imprimer par
    /// `mail account add`.
    ConsentUrl(String),
    /// Une écriture de compte a abouti, avec la phrase à montrer.
    ///
    /// Une phrase et non un accusé muet : ce que l'écriture a fait n'est pas toujours ce que
    /// l'utilisateur croit avoir demandé — réadopter un jeton du trousseau, par exemple, n'a
    /// rien écrit dans le trousseau, et il doit pouvoir le lire.
    AccountWritten {
        /// Ce qui l'a demandée : seul son formulaire se ferme.
        from: AccountWork,
        said: String,
    },
    /// La réponse à [`Request::Moves`], échec compris.
    Moves(crate::filing::Answer),
    /// La réponse à [`Request::Refused`], échec compris.
    Refused(crate::refused::Answer),
    /// Les brouillons, du plus récemment touché au plus ancien.
    Drafts {
        /// Rendu tel que demandé : voir [`Request::Drafts`].
        opening: Option<i64>,
        found: Vec<dto::Draft>,
    },
    /// Un brouillon a été enregistré — ou effacé parce qu'il était vide.
    ///
    /// L'identifiant rendu est celui à renvoyer au prochain enregistrement : sans lui, chaque
    /// enregistrement créerait une nouvelle ligne. `None` quand le brouillon était vide.
    ///
    /// La fenêtre est celle qui a enregistré, et ce n'est pas toujours celle qui est ouverte :
    /// ouvrir un second message range le premier.
    Saved {
        window: u64,
        id: Option<i64>,
    },
    /// Un brouillon n'a pas pu être enregistré. **Il revient avec l'échec** : sa fenêtre est
    /// souvent déjà fermée, et ce serait le seul exemplaire de ce que l'utilisateur a écrit.
    SaveFailed {
        draft: Box<Compose>,
        message: String,
        transport: bool,
    },
    /// Un brouillon est supprimé, ou n'existait déjà plus.
    DraftDeleted {
        id: i64,
    },
    /// Un brouillon n'a pas pu être supprimé.
    DraftKept {
        id: i64,
        message: String,
        transport: bool,
    },
    /// Les filtres d'un compte, dans l'ordre.
    Filters {
        account: i64,
        found: Vec<dto::Filter>,
    },
    /// Un filtre enregistré, tel que le démon l'a rangé.
    FilterSaved(Box<dto::Filter>),
    /// Un filtre supprimé : la liste du compte est à relire. `false` : il n'existait déjà plus.
    FilterDeleted {
        account: i64,
        deleted: bool,
    },
    /// L'application d'un filtre est en file chez le démon : le job à suivre.
    FilterJob {
        id: i64,
        dry_run: bool,
        job: Box<dto::Job>,
    },
    /// La signature d'un compte, telle que le store la rend. `None` : ce compte n'en a pas.
    Signature {
        account: i64,
        found: Option<mailhtml::rich::Document>,
    },
    /// Un message est en file. L'interface le verra dans le prochain `outbox.list`.
    Queued(Box<dto::Queued>),
    /// Une annulation a été tranchée par le store : `cancelled` si la ligne a été retirée.
    ///
    /// **Faux n'est pas une erreur**, c'est une course perdue : le facteur avait déjà pris la
    /// ligne. `draft` est le message remis dans les brouillons ; absent d'un démon d'avant.
    Cancelled {
        id: i64,
        cancelled: bool,
        draft: Option<Box<dto::Draft>>,
        /// Le nom des pièces que ce brouillon n'a plus.
        missing: Vec<String>,
    },
    /// Une annulation n'a plus trouvé sa ligne : annulée ou retirée, d'ici ou d'un autre poste. Un démon
    /// d'avant ne fait pas la différence, et rend [`Reply::Cancelled`].
    CancelGone {
        id: i64,
    },
    /// Une écriture a été acceptée. L'interface en verra l'effet au prochain `Changed`.
    Acknowledged,
    /// Une tâche de fond a été mise en file. L'interface la verra dans le prochain `jobs.list`.
    Started,
    /// Le store a bougé. Vient du fil d'abonnement, sans que l'interface l'ait demandé.
    Changed,
    /// Le transport est revenu. Émis une fois, après un échec.
    Online,
    /// Le service est trop ancien pour réunir les boîtes de réception.
    HomeUnknown,
    /// Il sait les réunir : la réponse à [`Request::JoinedInbox`].
    HomeKnown,
    /// Le service a répondu à un envoi ou à son annulation, et sa réponse ne se lit pas : **ni fait, ni
    /// raté**. `what` est celui de [`Reply::Failed`].
    Unsure {
        what: &'static str,
    },
    /// Un appel refusé ou en échec. `what` nomme la demande, pour que l'interface sache quel
    /// état marquer en erreur.
    Failed {
        what: &'static str,
        message: String,
        /// Vrai si c'est le **transport** qui a échoué, et non le service qui a refusé.
        ///
        /// La distinction est le critère 9 : « service injoignable » met l'interface en mode
        /// dégradé visible, alors qu'un `search.query` mal formé est une erreur de
        /// l'utilisateur. Les confondre ferait afficher « hors ligne » sur une faute de frappe.
        transport: bool,
    },
}

/// Un message ouvert, **corps déjà découpé**.
///
/// ## Pourquoi le découpage se fait ici et pas dans l'interface
///
/// `mailhtml::blocks` analyse une entrée hostile. Sur un corps au plafond de deux mégaoctets, il
/// prend ~6 ms — mesuré — et c'était vingt secondes avant que son tokeniseur d'attributs soit
/// réécrit. Six millisecondes, c'est déjà un tiers d'une image à 60 fps ; vingt secondes,
/// c'était l'interface figée par un mail.
///
/// Le faire dans le fil, une fois par message, met les deux hors du chemin du dessin : quel que
/// soit le coût futur de l'analyse, il ne peut plus faire tomber une image.
#[derive(Debug)]
pub struct Opened {
    pub message: dto::Message,
    /// Le corps en blocs affichables. Vide quand le message n'a pas de partie HTML.
    pub body: Vec<mailhtml::blocks::Block>,
    /// Les pièces que le corps montre en image, à demander par `Order::Inline`. Vide le plus
    /// souvent, et toujours avec un démon plus ancien.
    pub inline: Vec<crate::pieces::InlineWanted>,
    /// Ce que le service a coûté, mesuré **sur ce fil** : appel, transport, décodage,
    /// découpage du corps.
    ///
    /// ## Pourquoi ce chiffre voyage avec la réponse
    ///
    /// Le délai que l'interface peut mesurer est arrondi à la cadence du compositeur : une
    /// réponse arrivée entre deux images n'est vue qu'à la suivante. Un relevé de 32 ms sur un
    /// écran à 60 Hz est donc compatible avec 3 ms de travail et une image d'attente — et
    /// confondre les deux est exactement l'erreur qui avait déjà été commise sur le critère 2.
    ///
    /// Le coût du service, lui, ne dépend pas de la cadence. Les deux chiffres se rapportent
    /// ensemble : l'un est ce que l'utilisateur attend, l'autre est ce dont on répond.
    pub served_ms: f64,
}

/// Ce que la coquille monte derrière elle.
pub enum Backend {
    /// Le service dans le processus. Rien n'écoute, pas de jeton.
    ///
    /// Partagé avec `main`, qui l'arrête une fois la fenêtre fermée : voir `maild::Service::stop`.
    Embedded(Arc<maild::Service>),
    /// Un démon déjà en place. Le jeton vient du trousseau du système.
    Remote { host: String, token: String },
}

impl std::fmt::Debug for Backend {
    /// À la main : le dérivé écrirait le jeton du démon.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Embedded(_) => f.write_str("Embedded"),
            Self::Remote { host, .. } => f
                .debug_struct("Remote")
                .field("host", host)
                .finish_non_exhaustive(),
        }
    }
}

/// La poignée que l'interface garde.
#[derive(Debug)]
pub struct Worker {
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    /// Les pièces jointes lues, sur leur propre canal : voir `crate::fetching`.
    fetched: Receiver<Fetched>,
    /// Posée une fois l'interface créée : c'est par là que les fils la réveillent.
    context: Arc<OnceLock<egui::Context>>,
    /// Vrai quand le dos est un démon distant. Ne change jamais.
    remote: bool,
}

impl Worker {
    /// Un fil qui n'existe pas : de quoi monter une coquille dans un test.
    #[cfg(test)]
    pub(crate) fn idle() -> Self {
        Self::listened().0
    }

    /// Le même, devant un service distant.
    #[cfg(test)]
    pub(crate) fn far() -> Self {
        Self {
            remote: true,
            ..Self::idle()
        }
    }

    /// Un fil joué par un test : ce qu'on lui demande se lit, ce qu'il répond s'écrit.
    #[cfg(test)]
    pub(crate) fn listened() -> (Self, Receiver<Request>, Sender<Reply>) {
        let (requests, asked) = channel();
        let (says, replies) = channel();
        let (_, fetched) = channel();
        let worker = Self {
            requests,
            replies,
            fetched,
            context: Arc::default(),
            remote: false,
        };
        (worker, asked, says)
    }

    /// Démarre les fils autour d'un dos, embarqué ou distant.
    ///
    /// Le dos est **déplacé** dans les fils : personne d'autre ne le touche, donc il n'y a pas
    /// de verrou de plus à prendre côté interface.
    #[must_use]
    pub fn start(backend: Backend, drafts: Arc<crate::pieces::Drafts>) -> Self {
        // Relevé avant que le dos ne parte dans les fils : la page de paramètres doit savoir
        // si elle peut écrire, et le demander au fil ferait un aller-retour pour une valeur
        // qui ne change jamais de la vie du processus.
        let remote = matches!(backend, Backend::Remote { .. });
        let (requests, inbox) = channel::<Request>();
        let (outbox, replies) = channel::<Reply>();
        let context: Arc<OnceLock<egui::Context>> = Arc::new(OnceLock::new());
        let (parts, fetched) = channel::<Fetched>();
        let fetcher = Fetcher::new(origin(&backend), drafts, parts, downloads_dir, {
            let context = Arc::clone(&context);
            move || wake(&context)
        });

        // Deux liens indépendants, un par fil. En embarqué c'est la même boîte derrière le même
        // verrou ; en distant ce sont deux connexions TCP, ce qui est exactement ce qu'il faut :
        // l'abonnement dort trente secondes, il ne doit pas retenir la connexion des lectures.
        let (first, second) = Link::pair(backend);

        spawn_named("mailcore-shell-api", {
            let context = Arc::clone(&context);
            let outbox = outbox.clone();
            move || interactive(first, &fetcher, &inbox, &outbox, &context)
        });
        spawn_named("mailcore-shell-abonnement", {
            let context = Arc::clone(&context);
            move || subscribe(second, &outbox, &context)
        });

        Self {
            requests,
            replies,
            fetched,
            context,
            remote,
        }
    }

    /// Vrai quand le service est au bout du réseau.
    ///
    /// Ce que la page de paramètres lit pour savoir si elle peut écrire : les comptes se
    /// déclarent sur la machine du démon, parce que c'est son trousseau qui porte le secret.
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.remote
    }

    /// Donne aux fils de quoi réveiller l'interface. À appeler une fois, à la création.
    pub fn attach(&self, context: &egui::Context) {
        // `set` échoue si le contexte est déjà posé : c'est un appel en trop, pas une erreur.
        let _ = self.context.set(context.clone());
    }

    /// Envoie une demande. Silencieuse si le fil est mort : l'interface reste utilisable.
    pub fn ask(&self, request: Request) {
        if self.requests.send(request).is_err() {
            tracing::warn!("le fil d'API ne répond plus");
        }
    }

    /// Récupère les réponses arrivées depuis la dernière image.
    ///
    /// Sans attendre, et **toutes** d'un coup : traiter une seule réponse par image ferait
    /// prendre 41 images à un chargement de 41 pages.
    pub fn drain(&self) -> Vec<Reply> {
        let mut out = Vec::new();
        loop {
            match self.replies.try_recv() {
                Ok(reply) => out.push(reply),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => return out,
            }
        }
    }

    /// Récupère les pièces jointes arrivées depuis la dernière image. À appeler à côté de
    /// [`Worker::drain`] ; sans attendre non plus.
    pub fn fetched(&self) -> Vec<Fetched> {
        self.fetched.try_iter().collect()
    }
}

/// D'où viennent les octets des pièces, pour ce dos.
fn origin(backend: &Backend) -> Origin {
    match backend {
        Backend::Embedded(service) => Origin::Embedded(service.api.clone()),
        Backend::Remote { host, token } => Origin::Remote {
            host: host.clone(),
            token: token.clone(),
        },
    }
}

/// Démarre un fil nommé, et se contente de le dire si le système refuse.
///
/// Sans ces fils l'application ne lit rien, mais elle s'ouvre quand même sur un état vide et un
/// message — ce qui vaut mieux qu'une fenêtre qui n'apparaît jamais.
///
/// Rend faux dans ce cas.
fn spawn_named(name: &str, body: impl FnOnce() + Send + 'static) -> bool {
    let started = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(body);
    if let Err(source) = &started {
        tracing::error!(%source, fil = name, "fil non démarré");
    }
    started.is_ok()
}

/// Le résultat d'un appel, en trois cas et pas deux.
///
/// **La distinction entre un refus et une panne est le critère 9.** Un `search.query` mal formé
/// est une erreur de l'utilisateur, et l'interface doit l'afficher comme telle ; un service
/// injoignable est un mode dégradé, et l'interface doit le dire et garder ce qu'elle a.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Le service a répondu.
    Done(Value),
    /// Le service a refusé : paramètres invalides, message absent, lecture interrompue.
    Refused(String),
    /// Le service ne connaît pas la méthode : il est trop ancien, et le restera.
    Unknown(String),
    /// Le transport a échoué : rien n'a été servi, et rien ne le sera tant que ça dure.
    Down(String),
}

/// Ce que la page dit d'un compte enregistré. **Le mot de passe n'a pas été essayé** : le service va
/// le faire, et rien ici ne sait s'il est bon.
fn added(username: &str) -> String {
    format!("{username} est ajouté. mailcore essaie maintenant de relever son courrier.")
}

/// Les paramètres d'une recherche. Rien de neuf demandé : la forme d'avant, au mot près, celle qu'un
/// service ancien a toujours reçue.
fn search(asked: &Params) -> Value {
    if (asked.is_asked() || asked.places)
        && let Ok(params) = serde_json::to_value(asked)
    {
        return params;
    }
    let mut params = json!({"query": asked.query, "limit": asked.limit});
    if asked.sort == Sort::Date {
        params["sort"] = json!("date");
    }
    params
}

/// Le refus d'un service, selon son code.
fn refusal(code: Option<i64>, message: String) -> Outcome {
    if code == Some(i64::from(mailapi::jsonrpc::METHOD_NOT_FOUND)) {
        Outcome::Unknown(message)
    } else {
        Outcome::Refused(message)
    }
}

/// Les comptes que Thunderbird connaît, et si le coffre a déjà leur mot de passe. `stored` ne rend
/// que sa présence.
fn known_accounts(
    profiles: &[camino::Utf8PathBuf],
    stored: impl Fn(&str, &str, &str) -> bool,
) -> Vec<crate::settings::Known> {
    maild::config::thunderbird_mailboxes(profiles)
        .into_iter()
        .map(|it| {
            let mut known = crate::settings::Known::from(it);
            let form = &known.form;
            known.stored = stored(&form.host, &form.username, &form.auth);
            known
        })
        .collect()
}

/// Le lien d'un fil vers le service. **Le seul endroit qui sait par où passe un appel.**
pub(crate) enum Link {
    /// Le service dans le processus.
    Embedded {
        api: maild::api::jsonrpc::Api,
        /// La boîte, pour ce que l'API ne sert pas.
        ///
        /// Un seul usage : ranger une pièce jointe dans le magasin de blobs. `outbox.send`
        /// désigne les pièces par leur **contenu** et jamais par un chemin — voir
        /// `mailsmtp::compose::Attachment` — donc quelqu'un doit mettre le fichier dans le
        /// magasin avant, et ce quelqu'un doit être **du côté du fichier**.
        ///
        /// En embarqué, c'est ici : le chemin ne traverse aucune frontière de processus, et
        /// aucune capacité nouvelle n'est donnée à personne. En distant, ce sont les octets qui
        /// partent : voir [`Link::stage`].
        mailbox: std::sync::Arc<std::sync::Mutex<mailcore::Mailbox>>,
        /// Les profils Thunderbird que ce lancement a le droit de lire : aucun pendant une capture.
        profiles: Vec<camino::Utf8PathBuf>,
        /// Créé à la première utilisation, sur le fil qui s'en sert : `handle_message` est
        /// `async` et `store.wait` a besoin d'une horloge.
        runtime: Option<tokio::runtime::Runtime>,
    },
    /// Un démon joint en HTTP.
    Remote {
        host: String,
        token: String,
        /// La connexion, reconstruite après une panne. `mailapi::client` la réutilise d'un appel
        /// à l'autre : ouvrir un TCP par requête ajouterait une poignée de main à chaque page.
        client: Option<mailapi::client::Client>,
    },
}

impl Link {
    /// Un second lien vers le même service, pour un travail qui a son propre fil.
    fn another(&self) -> Self {
        match self {
            Self::Embedded {
                api,
                mailbox,
                profiles,
                ..
            } => Self::Embedded {
                api: api.clone(),
                mailbox: Arc::clone(mailbox),
                profiles: profiles.clone(),
                runtime: None,
            },
            Self::Remote { host, token, .. } => Self::Remote {
                host: host.clone(),
                token: token.clone(),
                client: None,
            },
        }
    }

    /// Les deux liens dont les deux fils ont besoin.
    fn pair(backend: Backend) -> (Self, Self) {
        match backend {
            Backend::Embedded(service) => {
                // La poignée d'API est clonable et partage la même boîte derrière le même
                // verrou : deux liens, un seul store, aucun état dupliqué.
                let link = || Self::Embedded {
                    api: service.api.clone(),
                    mailbox: Arc::clone(&service.mailbox),
                    profiles: service.jobs.sources().paths().to_vec(),
                    runtime: None,
                };
                (link(), link())
            }
            Backend::Remote { host, token } => (
                Self::Remote {
                    host: host.clone(),
                    token: token.clone(),
                    client: None,
                },
                Self::Remote {
                    host,
                    token,
                    client: None,
                },
            ),
        }
    }

    /// Range un fichier dans le magasin de blobs, et rend de quoi le joindre.
    ///
    /// ## Pourquoi ça ne passe pas par l'API
    ///
    /// `outbox.send` désigne les pièces jointes par leur **contenu** et jamais par un chemin :
    /// un chemin dans une demande de client donnerait, à quiconque détient le jeton du démon, la
    /// lecture de n'importe quel fichier de la machine. Quelqu'un doit donc mettre le fichier
    /// dans le magasin avant, et ce quelqu'un doit être **du côté du fichier**.
    ///
    /// En embarqué, c'est ce fil : le chemin ne traverse aucune frontière de processus, et
    /// aucune capacité nouvelle n'est donnée à personne.
    ///
    /// ## En distant, ce sont les octets qui voyagent
    ///
    /// Le fichier est lu ici et déposé chez le démon, qui rend son empreinte — voir
    /// `mailapi::ATTACHMENTS_PATH`. Le chemin, lui, ne part pas plus qu'en embarqué.
    ///
    /// **Sur une connexion à lui** : le dépôt dure ce que dure la liaison, et celle des lectures
    /// doit rester libre. [`interactive`] lui donne aussi son propre fil.
    fn stage(&mut self, path: &camino::Utf8Path) -> Result<dto::Attached, String> {
        let mut file = std::fs::File::open(path.as_std_path())
            .map_err(|source| format!("{path} illisible : {source}"))?;
        let size = file
            .metadata()
            .map_err(|source| format!("taille de {path} : {source}"))?
            .len();
        let filename = path.file_name().unwrap_or("piece-jointe").to_owned();

        let mailbox = match self {
            Self::Embedded { mailbox, .. } => mailbox,
            Self::Remote { host, token, .. } => {
                let deposited = mailapi::client::Client::connect(host, token)
                    .and_then(|client| client.deposit(&mut file, size))
                    .map_err(|source| format!("{filename} : {source}"))?;
                return Ok(dto::Attached {
                    filename,
                    blob: deposited.blob,
                    size: deposited.size,
                });
            }
        };

        // La boîte ne dit qu'où ranger : l'écriture se fait sans elle, sinon toutes les lectures
        // attendraient le disque.
        let blobs = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .store()
            .blobs_apart();
        // `put_reader` hache et compresse au passage : une pièce de 25 Mo se range sans être
        // chargée. C'est le critère 3, et la règle 4 du `CLAUDE.md`.
        let put = blobs
            .put_reader(&mut file)
            .map_err(|source| format!("mise au magasin de {path} : {source}"))?;

        Ok(dto::Attached {
            filename,
            blob: put.hash.to_hex(),
            size,
        })
    }

    /// Ce que la page de paramètres refuse de faire à distance, et pourquoi.
    ///
    /// La même règle que `mail account …` en mode `--daemon` : le trousseau qui porte le secret
    /// est celui de la machine du démon, et un secret ne traverse pas le réseau pour aller s'y
    /// ranger. Un texte partagé, parce que quatre refus rédigés séparément finiraient par dire
    /// quatre choses.
    const REMOTE_REFUSAL: &'static str = "les comptes se déclarent sur la machine du démon : c'est son trousseau qui porte le \
         secret";

    /// Le store local, ou le refus qui explique pourquoi il n'y en a pas.
    fn local(&mut self) -> Result<&std::sync::Arc<std::sync::Mutex<mailcore::Mailbox>>, String> {
        match self {
            Self::Embedded { mailbox, .. } => Ok(mailbox),
            Self::Remote { .. } => Err(Self::REMOTE_REFUSAL.to_owned()),
        }
    }

    /// Les comptes, serveur et état du trousseau compris.
    ///
    /// ## Pourquoi ça ne passe pas par `accounts.list`
    ///
    /// Parce que `accounts.list` ne rend **ni hôte ni port**, délibérément — critère 7 de
    /// `docs/PHASE-3.md`. Les y ajouter pour faire marcher une page de paramètres donnerait
    /// l'infrastructure de lecture de quelqu'un à tout client qui détient le jeton, pour le
    /// confort d'un écran qui n'existe qu'en local. La page lit donc le store directement.
    fn accounts_detail(&mut self) -> Result<Vec<crate::settings::AccountDetail>, String> {
        let mailbox = self.local()?;
        let guard = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let unreadable = |source| format!("comptes illisibles : {source}");
        let accounts = guard.store().usable_accounts().map_err(unreadable)?;
        let named = guard.store().accounts().map_err(unreadable)?;
        drop(guard);

        // Un compte sans serveur lisible — repris des fichiers de Thunderbird, il n'en a pas — se
        // montre avec son courrier : il ne cache pas les autres.
        let mute = named
            .into_iter()
            .filter(|(id, ..)| accounts.iter().all(|it| it.id != *id))
            .map(|(id, _, name)| crate::settings::AccountDetail {
                id: id.0,
                name,
                server: String::new(),
                username: String::new(),
                security: String::new(),
                auth: String::new(),
                secret: false,
                submission: None,
                enabled: true,
            });

        Ok(accounts
            .iter()
            .map(|account| {
                let server = account.server.as_ref();
                crate::settings::AccountDetail {
                    id: account.id.0,
                    name: account.display_name.clone(),
                    server: server.map_or_else(
                        || "aucun serveur (compte importé)".to_owned(),
                        |it| format!("{}:{}", it.host, it.port),
                    ),
                    username: server.map_or_else(String::new, |it| it.username.clone()),
                    security: server.map_or_else(String::new, |it| it.security.as_str().to_owned()),
                    auth: server.map_or_else(String::new, |it| it.auth.as_str().to_owned()),
                    // La **présence**, jamais la valeur : `has_secret` ne lit pas le secret.
                    secret: server.is_some_and(|it| {
                        mailauth::session::has_secret(&it.host, &it.username, it.auth.as_str())
                    }),
                    submission: account
                        .submission
                        .as_ref()
                        .map(|it| format!("{}:{} {}", it.host, it.port, it.security.as_str())),
                    enabled: account.enabled,
                }
            })
            .chain(mute)
            .collect())
    }

    /// Déclare, ou redéclare, un compte.
    ///
    /// ## L'ordre : le trousseau d'abord, le store ensuite
    ///
    /// Repris de `mail account add`, et c'est le bon ordre. Si le secret n'arrive pas à
    /// s'enregistrer — session sans Secret Service, trousseau verrouillé — on ne veut pas d'un
    /// compte inscrit dans le store dont la synchronisation échouera sans dire pourquoi.
    ///
    /// ## Le secret n'est demandé que s'il manque
    ///
    /// Le trousseau survit au store : le 2026-09-11, les cinq entrées étaient intactes alors que
    /// le store était vide. Redemander un secret déjà rangé, c'est au mieux faire retaper un mot
    /// de passe, au pire refaire un consentement OAuth2 complet pour aboutir au jeton qu'on
    /// avait déjà.
    fn declare_account(&mut self, form: &crate::settings::AccountForm) -> Result<String, String> {
        use mailcore::{AuthKind, Security, Server};

        let host = form.host.trim();
        let username = form.username.trim();
        if host.is_empty() || username.is_empty() {
            return Err("un serveur et un identifiant, au minimum".to_owned());
        }
        let security = Security::parse(&form.security)
            .map_err(|_| format!("chiffrement `{}` : attendu tls ou starttls", form.security))?;
        let auth = AuthKind::parse(&form.auth)
            .map_err(|_| format!("mécanisme `{}` : attendu password ou oauth2", form.auth))?;
        let port = match form.port.trim() {
            "" => security.default_port(),
            given => given
                .parse()
                .map_err(|_| format!("port `{given}` : attendu un nombre"))?,
        };

        let server = Server {
            host: host.to_owned(),
            port,
            username: username.to_owned(),
            auth,
            security,
        };

        // Lu avant d'écrire quoi que ce soit : un envoi mal décrit ne laisse pas un compte à moitié.
        let submission = form
            .submission
            .as_ref()
            .map(|it| submission_server(it, username, auth))
            .transpose()?;

        let already = mailauth::session::has_secret(host, username, auth.as_str());
        let secret = form.secret.trim();
        let note = match (auth, already, secret.is_empty()) {
            // Un secret tapé l'emporte sur celui du trousseau : c'est le chemin du mot de passe
            // qui vient d'être changé chez le fournisseur.
            (AuthKind::Password, _, false) => {
                mailauth::store(host, username, secret)
                    .map_err(|source| format!("trousseau : {source}"))?;
                "secret enregistré dans le trousseau"
            }
            (AuthKind::Password, true, true) => "secret déjà dans le trousseau, réutilisé",
            (AuthKind::Password, false, true) => {
                return Err(
                    "tapez le mot de passe de ce compte : aucun n'est enregistré".to_owned(),
                );
            }
            (AuthKind::OAuth2, true, _) => "jeton OAuth2 déjà dans le trousseau, réadopté",
            (AuthKind::OAuth2, false, _) => {
                // Refusé plutôt que tenté : un consentement demande un navigateur, un écouteur
                // de bouclage et un identifiant client. Prétendre ici que ça a marché ferait
                // échouer la première moisson sans dire pourquoi.
                return Err(crate::settings::NO_CONSENT.to_owned());
            }
        };

        let mailbox = self.local()?;
        let guard = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let writer = guard
            .store()
            .writer()
            .map_err(|source| format!("store non inscriptible : {source}"))?;
        let account = writer
            .upsert_imap_account(username, &server)
            .map_err(|source| format!("écriture du compte : {source}"))?;
        // Redéclarer un compte le réactive : y reposer un secret veut dire qu'on veut qu'il
        // remarche. La même règle que `mail account add`.
        writer
            .set_account_enabled(account, true)
            .map_err(|source| format!("réactivation : {source}"))?;
        if let Some(submission) = &submission {
            writer
                .set_submission(account, Some(submission))
                .map_err(|source| format!("écriture du serveur d'envoi : {source}"))?;
        }
        writer
            .commit()
            .map_err(|source| format!("validation : {source}"))?;
        drop(guard);

        tracing::info!(compte = account.0, secret = note, "compte enregistré");
        Ok(added(username))
    }

    /// Écrit le serveur de soumission d'un compte.
    ///
    /// Le mode de chiffrement vient du formulaire et n'est **jamais** déduit : le deviner
    /// rétrograderait le chiffrement à l'insu de l'utilisateur. C'est la règle du `CLAUDE.md`,
    /// et la raison pour laquelle la page suggère un hôte dans un bouton plutôt que de le
    /// préremplir.
    fn set_submission(&mut self, form: &crate::settings::SubmissionForm) -> Result<String, String> {
        // Avant d'ouvrir le store : une saisie fausse se dit sans rien toucher.
        submission_server(form, "", mailcore::AuthKind::Password)?;

        let mailbox = self.local()?;
        let guard = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accounts = guard
            .store()
            .usable_accounts()
            .map_err(|source| format!("comptes illisibles : {source}"))?;
        let account = accounts
            .iter()
            .find(|it| it.id.0 == form.account)
            .ok_or_else(|| format!("aucun compte #{}", form.account))?;
        let reading = account
            .server
            .as_ref()
            .ok_or_else(|| format!("le compte #{} n'a pas de serveur", form.account))?;

        // L'identifiant et le mécanisme se replient sur ceux de la lecture — c'est le cas de
        // tous les fournisseurs du corpus. Le chiffrement, jamais : voir plus haut.
        let submission = submission_server(form, &reading.username, reading.auth)?;

        let writer = guard
            .store()
            .writer()
            .map_err(|source| format!("store non inscriptible : {source}"))?;
        writer
            .set_submission(account.id, Some(&submission))
            .map_err(|source| format!("écriture du serveur d'envoi : {source}"))?;
        writer
            .commit()
            .map_err(|source| format!("validation : {source}"))?;
        drop(guard);

        Ok(format!(
            "Compte #{} : envoi par {}:{} {}. Rien n'a été envoyé.",
            form.account,
            submission.host,
            submission.port,
            submission.security.as_str(),
        ))
    }

    /// Oublie le secret d'un compte et met sa synchronisation en pause.
    fn forget_account(&mut self, id: i64) -> Result<String, String> {
        let mailbox = self.local()?;
        let guard = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let accounts = guard
            .store()
            .usable_accounts()
            .map_err(|source| format!("comptes illisibles : {source}"))?;
        let account = accounts
            .iter()
            .find(|it| it.id.0 == id)
            .ok_or_else(|| format!("aucun compte #{id}"))?;
        let server = account
            .server
            .as_ref()
            .ok_or_else(|| format!("le compte #{id} n'a pas de serveur"))?;

        // **Les deux entrées, quel que soit le mécanisme déclaré.** Un compte a pu passer du
        // mot de passe applicatif à OAuth2 ; n'effacer que celle du jour laisserait l'autre au
        // trousseau, où personne ne pensera à la chercher après avoir lu « secret oublié ».
        mailauth::forget(&server.host, &server.username)
            .map_err(|source| format!("trousseau : {source}"))?;
        mailauth::session::forget_oauth2(&server.host, &server.username)
            .map_err(|source| format!("trousseau : {source}"))?;

        let oauth = server.auth == mailcore::AuthKind::OAuth2;
        let writer = guard
            .store()
            .writer()
            .map_err(|source| format!("store non inscriptible : {source}"))?;
        writer
            .set_account_enabled(account.id, false)
            .map_err(|source| format!("mise en pause : {source}"))?;
        writer
            .commit()
            .map_err(|source| format!("validation : {source}"))?;
        drop(guard);

        let mut said = format!(
            "Compte #{id} : secret oublié, synchronisation en pause. Le courrier déjà \
             téléchargé reste."
        );
        if oauth {
            // Le dire, parce que l'inverse se croit facilement : « j'ai retiré le compte, donc
            // l'application n'a plus accès ». Le jeton reste valide côté fournisseur.
            said.push_str(
                " Le jeton reste valide chez le fournisseur : le révoquer se fait dans son \
                 écran de sécurité.",
            );
        }
        Ok(said)
    }

    /// Appelle une méthode et rend son résultat.
    fn call(&mut self, method: &str, params: Value) -> Outcome {
        match self {
            Self::Embedded { api, runtime, .. } => {
                let runtime = match runtime {
                    Some(runtime) => runtime,
                    None => {
                        // Un runtime en fil courant : les lectures partent sur le pool bloquant
                        // et les tâches de fond de `maild` ont leur propre fil `std`.
                        match tokio::runtime::Builder::new_current_thread()
                            .enable_time()
                            .build()
                        {
                            Ok(built) => runtime.insert(built),
                            Err(source) => {
                                return Outcome::Down(format!("runtime non créé : {source}"));
                            }
                        }
                    }
                };
                runtime.block_on(embedded_call(api, method, params))
            }
            Self::Remote {
                host,
                token,
                client,
            } => {
                if client.is_none() {
                    match mailapi::client::Client::connect(host, token) {
                        Ok(opened) => *client = Some(opened),
                        // Un refus d'envoyer le jeton en clair n'est pas une panne passagère,
                        // c'est une configuration à corriger. Il sort quand même en `Down` :
                        // du point de vue de l'interface, le service est inatteignable.
                        Err(source) => return Outcome::Down(source.to_string()),
                    }
                }
                let Some(open) = client.as_mut() else {
                    return Outcome::Down("connexion absente".to_owned());
                };

                match open.call(method, params) {
                    Ok(result) => Outcome::Done(result),
                    // Le service a répondu, et il a dit non.
                    Err(mailapi::client::Error::Rpc(error)) => {
                        refusal(Some(error.code.into()), error.message)
                    }
                    // Une demande trop grosse est un refus de **cette** demande, pas une panne : le
                    // bandeau « injoignable » ferait attendre un retour qui a déjà eu lieu. La
                    // connexion est jetée, le démon ayant pu fermer sans tout lire.
                    Err(source @ mailapi::client::Error::Status(413)) => {
                        *client = None;
                        Outcome::Refused(source.to_string())
                    }
                    Err(source) => {
                        // Panne de transport : la connexion est jetée pour que l'appel suivant
                        // en rouvre une. Sans ça, un démon redémarré resterait « injoignable »
                        // jusqu'à la fermeture de la coquille.
                        *client = None;
                        Outcome::Down(source.to_string())
                    }
                }
            }
        }
    }
}

/// Sert un appel au service embarqué, par la fonction que le démon sert sur HTTP.
async fn embedded_call(api: &maild::api::jsonrpc::Api, method: &str, params: Value) -> Outcome {
    /// Un identifiant par appel. La valeur n'a pas d'importance — un seul appel est en vol à la
    /// fois sur un fil donné — mais l'omettre ferait de la requête une notification, à laquelle
    /// le service ne répond rien du tout.
    fn call_id() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    let message = json!({
        "jsonrpc": "2.0",
        "id": call_id(),
        "method": method,
        "params": params,
    });
    let text = match serde_json::to_string(&message) {
        Ok(text) => text,
        Err(source) => return Outcome::Refused(format!("requête non sérialisable : {source}")),
    };

    // `None` veut dire « pas de réponse » : impossible ici, puisque la requête porte un `id`.
    // Le traiter en panne plutôt qu'en refus est le bon choix — c'est le service qui n'a pas
    // fonctionné, pas la demande qui était mauvaise.
    let Some(response) = api.handle_message(&text).await else {
        return Outcome::Down("le service n'a rien répondu".to_owned());
    };
    extract(&response)
}

/// Vrai pour une réponse qui dit une panne de transport.
fn is_broken(reply: &Reply) -> bool {
    matches!(
        reply,
        Reply::Failed {
            transport: true,
            ..
        } | Reply::AttachFailed {
            transport: true,
            ..
        } | Reply::SaveFailed {
            transport: true,
            ..
        } | Reply::DraftKept {
            transport: true,
            ..
        } | Reply::MoreLost {
            transport: true,
            ..
        } | Reply::OpenFailed {
            transport: true,
            ..
        } | Reply::Moves(crate::filing::Answer::Failed {
            transport: true,
            ..
        }) | Reply::Refused(crate::refused::Answer::Failed {
            transport: true,
            ..
        })
    )
}

/// La réponse d'une écriture dont le fil ne démarre pas. Sans elle, l'interface l'attendrait pour
/// toujours, et refuserait de se fermer.
fn refused_thread(request: &Request) -> Reply {
    let message = "le système refuse de démarrer un fil : réessayez".to_owned();
    match request {
        Request::Attach { window, .. } => Reply::AttachFailed {
            window: *window,
            message,
            transport: false,
        },
        other => Reply::Failed {
            what: describe(other).0,
            message,
            transport: false,
        },
    }
}

/// La boucle du fil interactif : une demande, une réponse, un réveil.
fn interactive(
    mut link: Link,
    fetcher: &Fetcher,
    inbox: &Receiver<Request>,
    outbox: &Sender<Reply>,
    context: &Arc<OnceLock<egui::Context>>,
) {
    // L'état du transport, tel que ce fil le connaît. Il ne sert qu'à n'annoncer un retour
    // qu'une fois : l'interface n'a pas besoin d'un `Online` à chaque appel réussi. Partagé avec les
    // écritures, qui ont leur fil : une panne qu'elles découvrent se referme ici.
    let down = Arc::new(AtomicBool::new(false));

    // Le canal se ferme quand l'interface disparaît : c'est la condition d'arrêt du fil.
    while let Ok(request) = inbox.recv() {
        // **Le service est chronométré ici, et nulle part ailleurs.** Ce que l'interface peut
        // mesurer, elle le mesure par image : une réponse arrivée entre deux images n'est vue
        // qu'à la suivante, donc tout délai relevé là-bas est arrondi à la cadence du
        // compositeur. Le coût du service, lui, ne dépend pas d'elle. Voir le critère 5 dans
        // `docs/PHASE-1.md` : les deux chiffres disent deux choses, et confondre les deux est
        // l'erreur qui avait déjà été faite sur le critère 2.
        // **Le consentement part sur son propre fil, et ne revient pas par ici.** Il attend un
        // humain qui revient de son navigateur : le servir en ligne mettrait toute la boîte mail
        // en file derrière lui pendant cinq minutes. C'est la règle 3 du `CLAUDE.md` appliquée
        // au fil du service — l'interface ne bloquerait pas, mais elle n'aurait plus rien à
        // afficher, ce qui revient au même pour qui regarde.
        if let Request::Consent(form) = request {
            spawn_consent(*form, outbox.clone(), Arc::clone(context));
            continue;
        }

        // **Une pièce à lire non plus**, dans aucun des deux modes : voir `crate::fetching`.
        let request = match request {
            Request::FetchPart(order) => {
                fetcher.ask(order);
                continue;
            }
            Request::CancelPart { id, part } => {
                fetcher.cancel(id, part);
                continue;
            }
            other => other,
        };

        // **Ce qui écrit un contenu non plus** — une pièce, un envoi —, et pour la même raison : 25 Mo
        // sur une liaison lente, ou un disque saturé, dureraient une minute ou deux pendant
        // lesquelles aucun message ne s'ouvrirait. Un seul envoi à la fois : c'est l'interface qui
        // le tient (`drafting::InFlight`), et elle attend sa réponse avant de se fermer.
        if matches!(request, Request::Attach { .. } | Request::Send(_)) {
            let mut own = link.another();
            let (told, waker, cut) = (outbox.clone(), Arc::clone(context), Arc::clone(&down));
            let unstarted = refused_thread(&request);
            let started = spawn_named("mailcore-shell-ecriture", move || {
                let reply = serve(&mut own, request);
                if is_broken(&reply) {
                    cut.store(true, Ordering::SeqCst);
                }
                let _ = told.send(reply);
                wake(&waker);
            });
            if !started {
                let _ = outbox.send(unstarted);
                wake(context);
            }
            continue;
        }

        let at = std::time::Instant::now();
        let mut reply = serve(&mut link, request);
        if let Reply::Open { found, .. } = &mut reply
            && let Some(opened) = found.as_mut()
        {
            opened.served_ms = at.elapsed().as_secs_f64() * 1000.0;
        }
        if is_broken(&reply) {
            down.store(true, Ordering::SeqCst);
        } else if down.swap(false, Ordering::SeqCst) && outbox.send(Reply::Online).is_err() {
            return;
        }

        if outbox.send(reply).is_err() {
            return;
        }
        wake(context);
    }
}

/// La boucle d'abonnement : un appel long qui réveille l'interface quand le store bouge.
///
/// Aucune minuterie **de ce côté** : le client n'envoie rien tant qu'il n'a pas été réveillé,
/// et il apprend un import déclenché ailleurs — par la CLI, par un autre client — sans
/// interroger toutes les secondes. Le sondage existe, mais il est chez le démon, une fois pour
/// tous les clients.
///
/// **C'est aussi ce fil qui découvre qu'un démon distant est tombé**, sans que l'utilisateur ait
/// à cliquer : son `store.wait` échoue, et l'interface passe en mode dégradé visible.
fn subscribe(mut link: Link, outbox: &Sender<Reply>, context: &Arc<OnceLock<egui::Context>>) {
    /// Le délai d'un appel `store.wait`. Au-delà, le service rend `changed: false` et on
    /// rappelle : c'est ce qui permet au fil de constater que l'interface a disparu.
    const WAIT_MS: u64 = 30_000;
    /// Après une panne, ne pas marteler.
    const BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

    let mut known: Option<String> = None;
    let mut down = false;
    // Vrai dès que la révision connue est oubliée : ce qui a bougé depuis ne se verrait plus.
    let mut missed = false;

    /// Signale une panne de transport, une seule fois par épisode.
    fn report(
        outbox: &Sender<Reply>,
        context: &Arc<OnceLock<egui::Context>>,
        down: &mut bool,
        message: String,
    ) -> bool {
        if *down {
            return true;
        }
        *down = true;
        let reply = Reply::Failed {
            what: "abonnement",
            message,
            transport: true,
        };
        if outbox.send(reply).is_err() {
            return false;
        }
        wake(context);
        true
    }

    loop {
        let revision = match &known {
            Some(revision) => revision.clone(),
            None => match link.call(mailapi::method::STORE_REVISION, Value::Null) {
                Outcome::Done(result) => match serde_json::from_value::<dto::Revision>(result) {
                    Ok(it) => {
                        // Ici, et pas après `store.wait` : sur une boîte calme, l'interface
                        // resterait « injoignable » le temps d'une attente entière.
                        if std::mem::take(&mut down) && outbox.send(Reply::Online).is_err() {
                            return;
                        }
                        if std::mem::take(&mut missed) && outbox.send(Reply::Changed).is_err() {
                            return;
                        }
                        wake(context);
                        known = Some(it.revision.clone());
                        it.revision
                    }
                    Err(_) => {
                        std::thread::sleep(BACKOFF);
                        continue;
                    }
                },
                Outcome::Refused(_) | Outcome::Unknown(_) => {
                    std::thread::sleep(BACKOFF);
                    continue;
                }
                Outcome::Down(message) => {
                    if !report(outbox, context, &mut down, message) {
                        return;
                    }
                    std::thread::sleep(BACKOFF);
                    continue;
                }
            },
        };

        let params = json!({"revision": revision, "timeout_ms": WAIT_MS});
        match link.call(mailapi::method::STORE_WAIT, params) {
            Outcome::Done(result) => {
                match serde_json::from_value::<dto::Change>(result) {
                    Ok(change) if change.changed => {
                        known = Some(change.revision);
                        if outbox.send(Reply::Changed).is_err() {
                            return;
                        }
                        wake(context);
                    }
                    // Délai expiré sans changement : rappeler immédiatement, c'est le régime
                    // normal d'un client au repos.
                    Ok(_) => {}
                    Err(_) => {
                        known = None;
                        missed = true;
                        std::thread::sleep(BACKOFF);
                    }
                }
            }
            Outcome::Refused(_) | Outcome::Unknown(_) => {
                known = None;
                missed = true;
                std::thread::sleep(BACKOFF);
            }
            Outcome::Down(message) => {
                known = None;
                missed = true;
                if !report(outbox, context, &mut down, message) {
                    return;
                }
                std::thread::sleep(BACKOFF);
            }
        }
    }
}

/// Réveille l'interface, si elle est déjà là.
fn wake(context: &Arc<OnceLock<egui::Context>>) {
    if let Some(context) = context.get() {
        context.request_repaint();
    }
}

/// Le nom d'un consentement qui a échoué. À lui, et pas « compte » : lui seul arrête l'attente du
/// navigateur, qui peut être celle d'un autre compte.
pub const CONSENT: &str = "consentement";

/// Une écriture de compte, telle que la page l'a demandée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountWork {
    Declare,
    Submission,
    Forget,
    Consent,
}

/// Déroule un consentement OAuth2 sur un fil à lui, et rend compte par le canal des réponses.
///
/// ## Pourquoi un fil de plus, et pourquoi il n'est pas joint
///
/// L'attente est celle d'un humain : il doit voir un écran de fournisseur, lire, cliquer. Cinq
/// minutes au plafond. Un fil détaché plutôt qu'une poignée gardée, parce qu'il n'y a rien à
/// attendre de lui — il parle par le canal, comme les deux autres, et si l'interface disparaît
/// avant lui son envoi échoue et il s'arrête.
///
/// ## Le trousseau, et rien d'autre
///
/// Ce fil n'a **pas** de `Link`, donc pas d'accès au store. Il écrit dans le trousseau et c'est
/// tout ; la déclaration du compte reste un geste séparé, que l'utilisateur fait ensuite avec un
/// secret désormais présent. Deux étapes plutôt qu'une : un consentement réussi suivi d'une
/// écriture de store ratée laisserait un jeton orphelin, et surtout la page dirait « compte
/// enregistré » d'un compte qui ne l'est pas.
fn spawn_consent(
    form: crate::settings::ConsentForm,
    outbox: Sender<Reply>,
    context: Arc<OnceLock<egui::Context>>,
) {
    spawn_named("mailcore-shell-consentement", move || {
        let host = form.host.trim().to_owned();
        let username = form.username.trim().to_owned();

        let written = |said: String| Reply::AccountWritten {
            from: AccountWork::Consent,
            said,
        };
        let failed = |message: String| Reply::Failed {
            what: CONSENT,
            message,
            // Pas un échec de transport : le service n'a rien à voir là-dedans, et marquer
            // l'interface « hors ligne » parce qu'un consentement a échoué serait faux.
            transport: false,
        };

        let Some(provider) = mailauth::oauth::Provider::for_host(&host) else {
            // Le point de terminaison de jeton n'est **pas** configurable, et ce refus est la
            // contrepartie visible de ce choix : le rendre configurable serait le moyen le plus
            // simple de faire envoyer un jeton de rafraîchissement ailleurs.
            let _ = outbox.send(failed(format!(
                "aucun fournisseur OAuth2 connu pour {host}. Utiliser un mot de passe \
                 applicatif avec le mécanisme `password`."
            )));
            wake(&context);
            return;
        };

        let credentials = mailauth::oauth::ClientCredentials {
            client_id: form.client_id.trim().to_owned(),
            client_secret: Some(form.client_secret.trim().to_owned()).filter(|it| !it.is_empty()),
        };
        let redirect_port = form.redirect_port.trim().parse().ok();

        // L'URL part vers l'interface **au moment où elle est connue**, avant l'attente : c'est
        // le seul instant où elle sert à quelque chose.
        let announce = |url: &str| {
            let _ = outbox.send(Reply::ConsentUrl(url.to_owned()));
            wake(&context);
        };

        let reply = match mailauth::session::authorize(
            &provider,
            &credentials,
            &username,
            &announce,
            redirect_port,
        ) {
            Ok(tokens) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |it| it.as_secs() as i64);
                match mailauth::session::store_tokens(&host, &username, &credentials, &tokens, now)
                {
                    Ok(()) => written(format!(
                        "Accès autorisé pour {username}. Si vous avez choisi un autre compte dans \
                         le navigateur, la connexion sera refusée. Si ce compte est en pause, \
                         « Reconnecter… » le réactive sans rien redemander."
                    )),
                    Err(source) => failed(format!("trousseau : {source}")),
                }
            }
            Err(source) => failed(source.to_string()),
        };

        let _ = outbox.send(reply);
        wake(&context);
    });
}

/// Le serveur d'envoi d'un formulaire. **Le chiffrement n'est jamais deviné** : absent, il est refusé.
fn submission_server(
    form: &crate::settings::SubmissionForm,
    username: &str,
    auth: mailcore::AuthKind,
) -> Result<mailcore::Server, String> {
    let host = form.host.trim();
    if host.is_empty() {
        return Err("un serveur d'envoi, au minimum".to_owned());
    }
    let security = mailcore::Security::parse(&form.security)
        .map_err(|_| format!("chiffrement `{}` : attendu tls ou starttls", form.security))?;
    let port = match form.port.trim() {
        "" => security.submission_port(),
        given => given
            .parse()
            .map_err(|_| format!("port `{given}` : attendu un nombre"))?,
    };
    Ok(mailcore::Server {
        host: host.to_owned(),
        port,
        username: username.to_owned(),
        auth,
        security,
    })
}

/// Sert les demandes de la page de paramètres, qui ne passent pas par l'API.
///
/// Rend `None` pour tout le reste, que [`serve`] traite normalement. Un `match` qui rend une
/// option plutôt que quatre `if let` dans `serve` : le compilateur vérifie alors qu'aucune
/// demande de compte n'a été oubliée ici et ne part par erreur vers `describe`, où elle
/// n'aurait pas de méthode.
fn local_account_work(link: &mut Link, request: &Request) -> Option<Reply> {
    /// Le même traitement pour les trois écritures : une phrase, ou un refus qui n'est pas une
    /// panne de transport — rien n'a été demandé au service.
    fn wrote(from: AccountWork, outcome: Result<String, String>) -> Reply {
        match outcome {
            Ok(said) => Reply::AccountWritten { from, said },
            Err(message) => Reply::Failed {
                what: "compte",
                message,
                transport: false,
            },
        }
    }

    Some(match request {
        Request::AccountsDetail => match link.accounts_detail() {
            Ok(found) => Reply::AccountsDetail(found),
            Err(message) => Reply::Failed {
                what: "comptes",
                message,
                transport: false,
            },
        },
        Request::KnownAccounts => Reply::KnownAccounts(match link {
            // Rien n'y serait déclaré : la question ne se pose pas.
            Link::Remote { .. } => Vec::new(),
            Link::Embedded { profiles, .. } => {
                known_accounts(profiles, mailauth::session::has_secret)
            }
        }),
        Request::DeclareAccount(form) => wrote(AccountWork::Declare, link.declare_account(form)),
        Request::SetSubmission(form) => wrote(AccountWork::Submission, link.set_submission(form)),
        Request::ForgetAccount { id } => wrote(AccountWork::Forget, link.forget_account(*id)),
        _ => return None,
    })
}

/// Traduit une demande en appel, et la réponse en `Reply`.
///
/// La durée de chaque appel est journalisée en `debug` : c'est ce qui a permis de voir que les
/// 110 ms entre la première image et la première ligne étaient dans `folders.list`, et non dans
/// l'interface. Le **nom** de la méthode se journalise, ses paramètres non — un identifiant de
/// message ou une requête de recherche décrit ce que l'utilisateur lit (`docs/PRIVACY.md`, §8).
pub(crate) fn serve(link: &mut Link, request: Request) -> Reply {
    if let Request::Bootstrap { limit } = request {
        return bootstrap(link, limit);
    }
    // **Ranger une pièce jointe n'est pas un appel d'API**, et c'est le point : le chemin ne
    // traverse aucune frontière de processus. Voir `Link::stage`.
    if let Request::Attach { path, window } = &request {
        return match link.stage(path) {
            Ok(attached) => Reply::Attached {
                window: *window,
                attached: Box::new(attached),
            },
            Err(message) => Reply::AttachFailed {
                window: *window,
                message,
                // Pas un échec de transport : rien n'a été demandé au service. Le marquer
                // ainsi mettrait l'interface en mode dégradé pour un fichier illisible.
                transport: false,
            },
        };
    }

    // **La page de paramètres n'appelle pas l'API non plus**, et pour une raison plus forte que
    // celle des pièces jointes : elle écrit un secret. Une méthode `accounts.add` voudrait dire
    // qu'un client qui détient le jeton écrit dans le trousseau de la machine du démon, et que
    // le secret traverse le JSON-RPC pour y arriver. Voir `crate::settings`.
    if let Some(reply) = local_account_work(link, &request) {
        return reply;
    }

    if let Request::Moves(ask) = request {
        let (method, params) = ask.call();
        return Reply::Moves(ask.answer(link.call(method, params)));
    }
    if let Request::Refused(ask) = request {
        let (method, params) = ask.call();
        return Reply::Refused(ask.answer(link.call(method, params)));
    }

    let (what, method, params) = describe(&request);
    // Le service a répondu, donc il a pu faire : dire « échec » inviterait à envoyer deux fois.
    let unsure = matches!(request, Request::Send(_) | Request::Cancel { .. });
    let joined = matches!(request, Request::JoinedInbox);
    let failed = {
        // Une pièce reprise d'un message reçu échoue pour sa fenêtre, comme un fichier déposé ; un
        // brouillon refusé revient à l'interface, qui en tient sinon le seul exemplaire perdu.
        let (window, draft, open) = match &request {
            Request::StagePart { window, .. } => (Some(*window), None, None),
            Request::SaveDraft(it) => (None, Some(it.clone()), None),
            Request::Open { ask, .. } => (None, None, Some(*ask)),
            _ => (None, None, None),
        };
        let more = match &request {
            Request::Search(asked) if asked.after.is_some() => Some(asked.clone()),
            _ => None,
        };
        let deleting = match &request {
            Request::DeleteDraft { id } => Some(*id),
            _ => None,
        };
        move |message: String, transport: bool| match (window, draft, open) {
            (_, _, Some(ask)) => Reply::OpenFailed {
                ask,
                message,
                transport,
            },
            (Some(window), ..) => Reply::AttachFailed {
                window,
                message,
                transport,
            },
            (None, Some(draft), _) => Reply::SaveFailed {
                draft,
                message,
                transport,
            },
            (None, None, None) if more.is_some() => Reply::MoreLost {
                asked: more.unwrap_or_default(),
                message,
                transport,
            },
            (None, None, None) => match deleting {
                Some(id) => Reply::DraftKept {
                    id,
                    message,
                    transport,
                },
                None => Reply::Failed {
                    what,
                    message,
                    transport,
                },
            },
        }
    };
    let started = std::time::Instant::now();
    let outcome = link.call(method, params);
    tracing::debug!(
        methode = method,
        ms = started.elapsed().as_secs_f64() * 1000.0,
        "appel servi"
    );

    match outcome {
        Outcome::Done(result) => decode(request, result).unwrap_or_else(|message| {
            if unsure {
                Reply::Unsure { what }
            } else {
                failed(message, false)
            }
        }),
        Outcome::Unknown(_) if method == mailapi::method::MESSAGES_INBOX => Reply::HomeUnknown,
        // Un refus passager vient d'un service qui connaît la méthode.
        Outcome::Refused(_) if joined => Reply::HomeKnown,
        Outcome::Refused(message) | Outcome::Unknown(message) => failed(message, false),
        Outcome::Down(message) => failed(message, true),
    }
}

/// Sert le premier écran : les dossiers puis la première page, sans repasser par l'interface.
fn bootstrap(link: &mut Link, limit: u32) -> Reply {
    const WHAT: &str = "premier écran";

    /// Traduit un `Outcome` qui n'est pas un succès en échec pour l'interface.
    fn failed(outcome: Outcome, note: &str) -> Reply {
        match outcome {
            Outcome::Down(message) => Reply::Failed {
                what: WHAT,
                message,
                transport: true,
            },
            Outcome::Refused(message) | Outcome::Unknown(message) => Reply::Failed {
                what: WHAT,
                message,
                transport: false,
            },
            Outcome::Done(_) => Reply::Failed {
                what: WHAT,
                message: note.to_owned(),
                transport: false,
            },
        }
    }

    let folders: Vec<dto::Folder> = match link.call(mailapi::method::FOLDERS_LIST, Value::Null) {
        Outcome::Done(result) => match serde_json::from_value(result) {
            Ok(folders) => folders,
            Err(source) => {
                return Reply::Failed {
                    what: WHAT,
                    message: format!("liste de dossiers inattendue : {source}"),
                    transport: false,
                };
            }
        },
        other => return failed(other, "dossiers illisibles"),
    };

    // La boîte de réception, à défaut le premier dossier. Un store vide n'en a aucun : la
    // coquille s'ouvre alors sur son panneau d'import, ce qui est exactement ce qu'il faut.
    let Some(folder) = folders
        .iter()
        .find(|it| it.kind == "inbox")
        .or_else(|| folders.first())
        .map(|it| it.id)
    else {
        return Reply::Bootstrap {
            folders,
            folder: 0,
            page: Box::new(dto::Page {
                rows: Vec::new(),
                next: None,
                revision: String::new(),
            }),
        };
    };

    // Plusieurs boîtes : l'accueil les réunit. Un service trop ancien ne sait pas, et on ouvre alors
    // la première, comme avant.
    if inboxes(&folders) > 1 {
        let (method, params) = page_call(HOME, None, limit);
        match link.call(method, params) {
            Outcome::Done(result) => {
                if let Ok(page) = serde_json::from_value(result) {
                    return Reply::Bootstrap {
                        folders,
                        folder: HOME,
                        page: Box::new(page),
                    };
                }
            }
            Outcome::Unknown(_) => {}
            // Un refus passager : l'interface la redemande, et le dit s'il se répète.
            Outcome::Refused(_) => return Reply::Folders(folders),
            // Une panne ne dit rien de ce que le service sait faire.
            down => return failed(down, "page illisible"),
        }
    }

    let (method, params) = page_call(folder, None, limit);
    match link.call(method, params) {
        Outcome::Done(result) => match serde_json::from_value(result) {
            Ok(page) => Reply::Bootstrap {
                folders,
                folder,
                page: Box::new(page),
            },
            Err(source) => Reply::Failed {
                what: WHAT,
                message: format!("page inattendue : {source}"),
                transport: false,
            },
        },
        other => failed(other, "page illisible"),
    }
}

/// Le nom, la méthode et les paramètres d'une demande.
pub(crate) fn describe(request: &Request) -> (&'static str, &'static str, Value) {
    use mailapi::method as m;
    match request {
        // Servie par `bootstrap`, qui enchaîne deux méthodes : jamais décrite comme un appel
        // unique.
        // Toutes deux servies avant d'arriver ici : `bootstrap` enchaîne deux méthodes,
        // `Attach` n'en appelle aucune. Les décrire serait mentir sur ce qu'elles font.
        Request::Bootstrap { .. } => ("premier écran", m::FOLDERS_LIST, Value::Null),
        Request::Attach { .. } => ("pièce jointe", m::SERVER_HELLO, Value::Null),
        // Servies par `interactive`, sur leurs propres fils.
        Request::FetchPart(_) | Request::CancelPart { .. } => {
            ("pièce jointe", m::SERVER_HELLO, Value::Null)
        }
        // Les quatre demandes de la page de paramètres sont servies par `local_account_work`,
        // avant d'arriver ici : aucune n'a de méthode, et il n'y en aura pas. Leur en donner une
        // voudrait dire faire traverser un secret par l'API — voir `crate::settings`.
        Request::AccountsDetail
        | Request::KnownAccounts
        | Request::DeclareAccount(_)
        | Request::SetSubmission(_)
        | Request::ForgetAccount { .. }
        | Request::Consent(_) => ("compte", m::SERVER_HELLO, Value::Null),
        // Servie par `serve`, qui garde ce que le geste demandait pour rendre son échec.
        Request::Moves(_) => ("rangement", m::SERVER_HELLO, Value::Null),
        Request::Refused(_) => ("envoi refusé", m::SERVER_HELLO, Value::Null),
        Request::Hello => ("hello", m::SERVER_HELLO, Value::Null),
        Request::Folders => ("dossiers", m::FOLDERS_LIST, Value::Null),
        Request::Page {
            folder,
            after,
            limit,
        } => {
            let (method, params) = page_call(*folder, after.as_deref(), *limit);
            ("page", method, params)
        }
        Request::JoinedInbox => {
            let (method, params) = page_call(HOME, None, 1);
            ("accueil", method, params)
        }
        Request::Open {
            id, remote_images, ..
        } => (
            "message",
            m::MESSAGES_GET,
            json!({
                "id": id,
                "body": "html",
                "remote_images": remote_images,
                // Les `cid:` sont résolus ici, par rang : voir `Opened::inline`. Un démon plus
                // ancien ignore ce champ et les retire.
                "inline_images": true,
            }),
        ),
        Request::Thread { id } => ("fil", m::MESSAGES_THREAD, json!({"id": id})),
        Request::Source { of } => match of {
            SourceOf::Message(id) => ("source", m::MESSAGES_SOURCE, json!({"id": id})),
            SourceOf::Outgoing(id) => ("source", m::OUTBOX_SOURCE, json!({"id": id})),
        },
        Request::Search(asked) => ("recherche", m::SEARCH_QUERY, search(asked)),
        Request::Sources => ("sources", m::JOBS_SOURCES, Value::Null),
        Request::StartImport { source } => (
            "import",
            m::JOBS_START,
            json!({"kind": "import", "source": source}),
        ),
        Request::StartIndex => ("index", m::JOBS_START, json!({"kind": "index"})),
        // Le compte est désigné par son identifiant, que le client connaît déjà — `folders.list`
        // le porte. Ce n'est donc pas une capacité nouvelle.
        Request::StartSync { account } => (
            "synchronisation",
            m::JOBS_START,
            json!({"kind": "sync", "account": account}),
        ),
        Request::Jobs => ("tâches", m::JOBS_LIST, Value::Null),
        Request::SemanticStatus => ("sens", m::SEMANTIC_STATUS, Value::Null),
        Request::Accounts => ("comptes", m::ACCOUNTS_LIST, Value::Null),
        Request::MarkRead { id, folder } => (
            "marquage lu",
            m::MESSAGES_MARK_READ,
            json!({"id": id, "folder": folder}),
        ),
        Request::MarkUnread { id, folder } => (
            "marquage non lu",
            m::MESSAGES_MARK_UNREAD,
            json!({"id": id, "folder": folder}),
        ),
        Request::Decide { id, decision } => (
            "décision",
            m::OUTBOX_DECIDE,
            json!({"id": id, "decision": decision}),
        ),
        Request::Retry { id } => ("renvoi", m::OUTBOX_RETRY, json!({"id": id})),
        Request::Cancel { id } => ("annulation", m::OUTBOX_CANCEL, json!({"id": id})),
        Request::Complete { prefix, .. } => (
            "complétion",
            m::CONTACTS_COMPLETE,
            json!({"prefix": prefix}),
        ),
        Request::Outbox => ("file d'envoi", m::OUTBOX_LIST, Value::Null),
        Request::StagePart { id, part, .. } => (
            "reprise d'une pièce jointe",
            m::MESSAGES_STAGE_PART,
            json!({"id": id, "part": part}),
        ),
        Request::Drafts { .. } => ("brouillons", m::DRAFTS_LIST, Value::Null),
        Request::SaveDraft(it) => (
            "enregistrement du brouillon",
            m::DRAFTS_SAVE,
            json!({
                "id": it.draft,
                "account": it.account,
                // **Les champs tels que tapés**, pas découpés : rouvrir doit montrer ce qui
                // était à l'écran, fragment d'adresse compris.
                "to": it.to,
                "cc": it.cc,
                "bcc": it.bcc,
                "subject": it.subject,
                "body": it.text,
                "in_reply_to": it.in_reply_to,
                "references": it.references,
                "sign": it.sign,
                "attachments": it.attachments,
            }),
        ),
        Request::DeleteDraft { id } => (
            "suppression du brouillon",
            m::DRAFTS_DELETE,
            json!({"id": id}),
        ),
        Request::Send(it) => (
            "envoi",
            m::OUTBOX_SEND,
            json!({
                "account": it.account,
                "to": Compose::recipients(&it.to),
                "cc": Compose::recipients(&it.cc),
                "bcc": Compose::recipients(&it.bcc),
                "subject": it.subject,
                "text": it.text,
                // Le démon ajoute la signature du compte : voir `Compose::sign`.
                "signature": it.sign,
                "in_reply_to": it.in_reply_to,
                "references": it.references,
                "attachments": it.attachments,
            }),
        ),
        Request::Signature { account } => (
            "signature",
            m::ACCOUNTS_SIGNATURE,
            json!({"account": account}),
        ),
        Request::SetSignature { account, signature } => (
            "enregistrement de la signature",
            m::ACCOUNTS_SET_SIGNATURE,
            json!({"account": account, "signature": signature}),
        ),
        // « filtres » pour les cinq : la page les montre toutes au même endroit.
        Request::Filters { account } => ("filtres", m::FILTERS_LIST, json!({"account": account})),
        Request::SaveFilter(form) => (
            "filtres",
            m::FILTERS_SAVE,
            json!({
                "id": form.id,
                "account": form.account,
                "name": form.name,
                "enabled": form.enabled,
                "match_all": form.match_all,
                "conditions": form.conditions,
                "target": form.target,
            }),
        ),
        Request::DeleteFilter { id, .. } => ("filtres", m::FILTERS_DELETE, json!({"id": id})),
        Request::ReorderFilters { account, ids } => (
            "filtres",
            m::FILTERS_REORDER,
            json!({"account": account, "ids": ids}),
        ),
        Request::ApplyFilter { id, dry_run } => (
            "filtres",
            m::FILTERS_APPLY,
            json!({"id": id, "dry_run": dry_run}),
        ),
    }
}

/// Sort le `result` d'une réponse JSON-RPC, ou le refus qu'elle porte.
///
/// Une réponse illisible sort en `Down` et non en `Refused` : si le service parle un dialecte
/// qu'on ne comprend pas, ce n'est pas la demande qui était mauvaise.
fn extract(response: &str) -> Outcome {
    let mut parsed: Value = match serde_json::from_str(response) {
        Ok(parsed) => parsed,
        Err(source) => return Outcome::Down(format!("réponse illisible : {source}")),
    };

    if let Some(error) = parsed.get_mut("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("erreur sans message");
        return refusal(
            error.get("code").and_then(Value::as_i64),
            message.to_owned(),
        );
    }
    Outcome::Done(
        parsed
            .get_mut("result")
            .map(std::mem::take)
            .unwrap_or(Value::Null),
    )
}

/// Convertit le `result` dans le type attendu par la demande.
fn decode(request: Request, result: Value) -> Result<Reply, String> {
    fn from<T: serde::de::DeserializeOwned>(result: Value) -> Result<T, String> {
        serde_json::from_value(result).map_err(|source| format!("réponse inattendue : {source}"))
    }

    Ok(match request {
        // Servie par `bootstrap` : elle ne passe jamais par ici.
        Request::Bootstrap { .. } => {
            return Err("le premier écran ne se décode pas ici".to_owned());
        }
        // Servies par `local_account_work`, qui rend déjà une `Reply` : elles ne passent
        // jamais par ici non plus.
        Request::AccountsDetail
        | Request::KnownAccounts
        | Request::DeclareAccount(_)
        | Request::SetSubmission(_)
        | Request::ForgetAccount { .. }
        | Request::Moves(_)
        | Request::Refused(_)
        | Request::Consent(_) => {
            return Err("une demande de compte ne se décode pas ici".to_owned());
        }
        Request::Hello => Reply::Hello(from(result)?),
        Request::Folders => Reply::Folders(from(result)?),
        Request::Page { folder, after, .. } => Reply::Page {
            folder,
            after,
            page: Box::new(from(result)?),
        },
        Request::JoinedInbox => Reply::HomeKnown,
        Request::Open { ask, .. } => {
            // Le découpage du corps se fait **ici**, sur ce fil : voir `Opened`.
            let message: Option<dto::Message> = from(result)?;
            let found = Box::new(message.map(|message| {
                let body = message
                    .html
                    .as_ref()
                    .map_or_else(Vec::new, |html| mailhtml::blocks::blocks(&html.html));
                let inline = message.html.as_ref().map_or_else(Vec::new, |html| {
                    crate::pieces::inline_wanted(&html.html, &message.attachments)
                });
                Opened {
                    message,
                    body,
                    inline,
                    // Rempli par `interactive`, qui seul voit le début de l'appel.
                    served_ms: 0.0,
                }
            }));
            Reply::Open { ask, found }
        }
        Request::Thread { id } => Reply::Thread {
            of: id,
            thread: Box::new(from(result)?),
        },
        Request::Source { of } => Reply::Source {
            of,
            found: Box::new(from(result)?),
        },
        Request::Search(asked) => Reply::Search {
            asked,
            results: Box::new(from(result)?),
        },
        Request::Sources => Reply::Sources(from(result)?),
        // **Un accusé de réception, et non une liste vide.** Rendre `Reply::Jobs(vec![])`
        // faisait écraser la liste des tâches par un vide au moment précis où on venait d'en
        // lancer une : le panneau se vidait, et si l'utilisateur le refermait dans l'intervalle,
        // la relève cessait faute de tâche active visible.
        Request::StartImport { .. } | Request::StartIndex | Request::StartSync { .. } => {
            Reply::Started
        }
        Request::Jobs => Reply::Jobs(from(result)?),
        Request::SemanticStatus => Reply::SemanticStatus(from(result)?),
        Request::Accounts => Reply::Accounts(from(result)?),
        // Servie par `Link::stage`, jamais par un appel : elle ne passe pas ici.
        Request::Attach { .. } => {
            return Err("une pièce jointe ne se décode pas ici".to_owned());
        }
        // Servies par `crate::fetching`, sur leur propre canal.
        Request::FetchPart(_) | Request::CancelPart { .. } => {
            return Err("une pièce lue ne se décode pas ici".to_owned());
        }
        // **Un accusé, pas une valeur.** Le nombre de copies marquées n'intéresse pas
        // l'interface : ce qui l'intéresse est que la liste a changé, et c'est `Changed` qui le
        // dira. Même choix que `Reply::Started` pour les tâches de fond.
        Request::MarkRead { .. }
        | Request::MarkUnread { .. }
        | Request::Decide { .. }
        | Request::Retry { .. } => Reply::Acknowledged,
        Request::Complete { token, .. } => Reply::Complete {
            token,
            found: from(result)?,
        },
        Request::Outbox => Reply::Outbox(from(result)?),
        // La pièce rangée revient comme celle d'un fichier déposé : même type, même chemin
        // d'ajout au brouillon. L'interface n'a donc qu'une façon de joindre.
        Request::StagePart { window, .. } => Reply::Attached {
            window,
            attached: Box::new(from(result)?),
        },
        Request::Drafts { opening } => Reply::Drafts {
            opening,
            found: from(result)?,
        },
        Request::SaveDraft(it) => {
            // `null` veut dire « il n'y avait rien à garder » : le service a effacé, ou n'a
            // rien créé. Le distinguer d'un identifiant est ce qui évite d'enregistrer en
            // boucle une fenêtre vide.
            let saved: Option<dto::Draft> = from(result)?;
            Reply::Saved {
                window: it.window,
                id: saved.and_then(|it| it.id),
            }
        }
        // **La valeur compte ici, contrairement aux accusés voisins.** Une annulation refusée
        // n.est pas une panne : c.est une course perdue contre le facteur, et l.utilisateur doit
        // lire « trop tard » plutôt que « annulé » ou un message d.erreur.
        Request::Cancel { id } => {
            #[derive(serde::Deserialize)]
            struct Cancelled {
                cancelled: bool,
                // Un démon d'avant ne rend pas le message : voir `Shell::cancelled`.
                #[serde(default)]
                draft: Option<Box<dto::Draft>>,
                #[serde(default)]
                missing: Vec<String>,
                #[serde(default)]
                gone: bool,
            }
            let Cancelled {
                cancelled,
                draft,
                missing,
                gone,
            } = from(result)?;
            if gone && !cancelled {
                return Ok(Reply::CancelGone { id });
            }
            Reply::Cancelled {
                id,
                cancelled,
                draft,
                missing,
            }
        }
        // Un accusé, pas une valeur : ce qui intéresse l'interface est que la liste a changé,
        // et le `Changed` de l'abonnement le dira.
        Request::DeleteDraft { id } => Reply::DraftDeleted { id },
        Request::Send(_) => Reply::Queued(Box::new(from(result)?)),
        // Les deux rendent la signature **telle que le store la rend**, et pas celle qui a été
        // envoyée : c'est ce qui fait qu'un document vide revient à `None` sans que l'interface
        // ait à connaître cette règle.
        Request::Signature { account } | Request::SetSignature { account, .. } => {
            Reply::Signature {
                account,
                found: from(result)?,
            }
        }
        // L'ordre écrit revient comme une liste lue : le démon rend la liste rangée, et c'est
        // elle que la page montre — jamais l'ordre qu'elle a demandé.
        Request::Filters { account } | Request::ReorderFilters { account, .. } => Reply::Filters {
            account,
            found: from(result)?,
        },
        Request::SaveFilter(_) => Reply::FilterSaved(Box::new(from(result)?)),
        Request::DeleteFilter { account, .. } => {
            #[derive(serde::Deserialize)]
            struct Deleted {
                deleted: bool,
            }
            let it: Deleted = from(result)?;
            Reply::FilterDeleted {
                account,
                deleted: it.deleted,
            }
        }
        Request::ApplyFilter { id, dry_run } => Reply::FilterJob {
            id,
            dry_run,
            job: Box::new(from(result)?),
        },
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::{Compose, Link, Params, Reply, Request, Sort, Worker, serve};
    use crate::fetching::{Fetched, Fetcher, Order, Origin, Outcome, Reason};
    use crate::settings::{AccountForm, SubmissionForm};
    use mailcore::store::blobs::slow::Stall;

    /// Un lien vers un démon qui n'existe pas : aucune de ces demandes n'est censée
    /// l'atteindre, et c'est justement ce qu'on vérifie.
    fn remote() -> Link {
        Link::Remote {
            host: "127.0.0.1:1".to_owned(),
            token: "pas-un-vrai-jeton".to_owned(),
            client: None,
        }
    }

    /// Rien n'a encore essayé ce mot de passe : la phrase ne le dit pas bon.
    #[test]
    fn an_added_account_is_not_said_to_work() {
        let said = super::added("marie@exemple.invalid");
        assert!(
            said.starts_with("marie@exemple.invalid est ajouté."),
            "{said}"
        );
        assert!(said.contains("essaie maintenant"), "{said}");
    }

    /// Le chiffrement de l'envoi se lit, il ne se devine pas ; le port vide suit le chiffrement.
    #[test]
    fn a_sending_server_is_written_as_told() {
        let form = |security: &str, port: &str| SubmissionForm {
            account: 0,
            host: " envoi.exemple.fr ".to_owned(),
            port: port.to_owned(),
            security: security.to_owned(),
        };
        let written = |security: &str, port: &str| {
            super::submission_server(
                &form(security, port),
                "marie@exemple.fr",
                mailcore::AuthKind::Password,
            )
        };
        for (security, port, expected) in [
            ("tls", "", 465),
            ("starttls", "", 587),
            ("starttls", "2525", 2525),
        ] {
            let it = written(security, port).unwrap();
            assert_eq!((it.host.as_str(), it.port), ("envoi.exemple.fr", expected));
            assert_eq!(it.security.as_str(), security);
            assert_eq!(it.username, "marie@exemple.fr");
        }
        for (security, port) in [("", ""), ("none", ""), ("tls", "abc")] {
            assert!(written(security, port).is_err(), "{security} {port}");
        }
    }

    /// Le coffre est interrogé pour chaque compte trouvé, sous son serveur et son identifiant.
    #[test]
    fn the_vault_is_asked_about_each_account_thunderbird_knows() {
        let dir = tempfile::tempdir().unwrap();
        let profile = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mut prefs = String::from("user_pref(\"mail.accountmanager.accounts\", \"a1,a2\");\n");
        for (rank, name) in [(1, "claire"), (2, "paul")] {
            for (key, value) in [
                (format!("mail.account.a{rank}.server"), format!("s{rank}")),
                (format!("mail.server.s{rank}.type"), "imap".to_owned()),
                (
                    format!("mail.server.s{rank}.hostname"),
                    "imap.exemple.invalid".to_owned(),
                ),
                (
                    format!("mail.server.s{rank}.userName"),
                    format!("{name}@exemple.invalid"),
                ),
            ] {
                prefs.push_str(&format!("user_pref(\"{key}\", \"{value}\");\n"));
            }
        }
        std::fs::write(profile.join("prefs.js"), prefs).unwrap();
        let found = super::known_accounts(&[profile], |host, name, auth| {
            (host, name, auth) == ("imap.exemple.invalid", "paul@exemple.invalid", "password")
        });
        let stored: Vec<_> = found
            .iter()
            .map(|it| (it.address.as_str(), it.stored))
            .collect();
        assert_eq!(
            stored,
            [
                ("claire@exemple.invalid", false),
                ("paul@exemple.invalid", true)
            ]
        );
    }

    /// Le tri part sous le nom que le service attend, et seulement quand on le demande.
    #[test]
    fn a_search_names_its_order_as_the_service_reads_it() {
        use mailapi::dispatch::SearchParams;
        for (newest, wanted) in [(false, Sort::Relevance), (true, Sort::Date)] {
            let request = Request::Search(Box::new(Params {
                query: "facture".to_owned(),
                limit: Some(200),
                sort: wanted,
                ..Params::default()
            }));
            let (_, _, params) = super::describe(&request);
            assert_eq!(params.get("sort").is_some(), newest);
            // Un service ancien reçoit ce qu'il a toujours reçu, et rien d'autre.
            assert_eq!(params.as_object().unwrap().len(), 2 + usize::from(newest));
            let read: SearchParams = serde_json::from_value(params).unwrap();
            assert_eq!((read.sort, read.limit), (wanted, Some(200)));
        }
    }

    /// Une coupure pendant l'ouverture d'un message met hors ligne comme les autres ; un refus, non.
    #[test]
    fn a_cut_while_opening_a_message_counts_as_a_cut() {
        for transport in [true, false] {
            let reply = Reply::OpenFailed {
                ask: 1,
                message: "coupé".to_owned(),
                transport,
            };
            assert_eq!(super::is_broken(&reply), transport);
        }
    }

    /// Un compte repris des fichiers de Thunderbird n'a pas de serveur : la page le montre, avec les
    /// autres.
    #[test]
    fn an_account_without_a_server_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        {
            let store = mailcore::Store::open(root).unwrap();
            let writer = store.writer().unwrap();
            writer.upsert_account("imap", "Atelier").unwrap();
            writer.upsert_account("local", "Archives").unwrap();
            let server = mailcore::Server {
                host: "imap.exemple.invalid".to_owned(),
                port: 993,
                username: "paul@exemple.invalid".to_owned(),
                auth: mailcore::AuthKind::Password,
                security: mailcore::Security::Tls,
            };
            writer.upsert_imap_account("Paul", &server).unwrap();
            writer.commit().unwrap();
            // Le contrôle : c'est bien le store qui vidait la page, la lecture stricte le refuse.
            assert!(store.full_accounts().is_err());
        }
        let service =
            maild::Service::open(root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let (mut link, _) = Link::pair(super::Backend::Embedded(service.into()));
        let shown = link.accounts_detail().unwrap();
        let mut names: Vec<_> = shown.iter().map(|it| it.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["Archives", "Atelier", "Paul"]);
        for it in &shown {
            // Et le compte sain garde ses réglages : il n'est pas montré comme importé.
            let expected = if it.name == "Paul" { "password" } else { "" };
            assert_eq!(it.auth, expected, "{}", it.name);
        }
    }

    /// À distance, rien ne se déclare d'ici : le Thunderbird de cet ordinateur n'est pas lu.
    #[test]
    fn a_remote_window_does_not_read_thunderbird() {
        let said = super::local_account_work(&mut remote(), &Request::KnownAccounts);
        assert!(matches!(said, Some(Reply::KnownAccounts(it)) if it.is_empty()));
    }

    #[test]
    fn a_remote_service_gets_no_account_written_and_is_told_why() {
        // **La propriété qui compte de toute cette page.** Une méthode `accounts.add` ferait
        // écrire dans le trousseau de la machine du démon, et y transporterait le secret. Le
        // refus a lieu avant tout : le `Link` n'a pas de client ouvert, donc si l'une de ces
        // fonctions tentait un appel, le test échouerait par le délai de connexion plutôt que
        // par l'assertion.
        let form = AccountForm {
            host: "imap.exemple.fr".to_owned(),
            username: "marie@exemple.fr".to_owned(),
            secret: "jamais-transmis".to_owned(),
            ..AccountForm::new()
        };

        for refusal in [
            remote().declare_account(&form).unwrap_err(),
            remote()
                .set_submission(&SubmissionForm {
                    account: 1,
                    host: "smtp.exemple.fr".to_owned(),
                    port: String::new(),
                    security: "starttls".to_owned(),
                })
                .unwrap_err(),
            remote().forget_account(1).unwrap_err(),
            remote().accounts_detail().unwrap_err(),
        ] {
            // Le refus nomme le trousseau, donc la raison. « Non disponible » ferait chercher
            // une panne là où il y a une règle.
            assert!(refusal.contains("trousseau"), "refus muet : {refusal}");
            // Et il ne répète jamais ce qu'on lui a donné à écrire.
            assert!(!refusal.contains("jamais-transmis"));
        }
    }

    const TOKEN: &str = "jeton-de-test-suffisamment-long-pour-etre-realiste";

    /// Un lien vers ce service, pour servir une demande à la fois, dans l'ordre que le test veut.
    pub(crate) fn link(service: &maild::Service) -> Link {
        Link::Embedded {
            api: service.api.clone(),
            mailbox: std::sync::Arc::clone(&service.mailbox),
            profiles: Vec::new(),
            runtime: None,
        }
    }

    /// Un store neuf dont le compte sait envoyer.
    pub(crate) fn sending_account(root: &camino::Utf8Path) -> i64 {
        let store = mailcore::Store::open(root).unwrap();
        let server = |host: &str, port| mailcore::Server {
            host: host.to_owned(),
            port,
            username: "marie@exemple.invalid".to_owned(),
            auth: mailcore::AuthKind::Password,
            security: mailcore::Security::StartTls,
        };
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_imap_account("marie", &server("imap.exemple.invalid", 143))
            .unwrap();
        writer
            .set_submission(id, Some(&server("smtp.exemple.invalid", 587)))
            .unwrap();
        writer.commit().unwrap();
        id.0
    }

    /// Un vrai démon HTTP sur un store jetable, avec un compte qui peut mettre en file, et le lien
    /// qu'une coquille distante aurait vers lui. Le serveur d'envoi n'existe pas : rien ne part.
    fn daemon(root: &camino::Utf8Path) -> (Link, i64, maild::api::http::Handle) {
        let account = sending_account(root);
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let service =
            maild::Service::open(root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let handle = maild::api::http::Handle::new();
        let stopping = handle.clone();
        let config = maild::config::Config {
            store: root.to_owned(),
            listen: maild::config::Listen::Tcp(address),
            token: Some(TOKEN.to_owned()),
            mcp_token: None,
            tls_cert: None,
            tls_key: None,
            allow_plaintext: false,
            profiles: Vec::new(),
            ui_dir: None,
        };
        std::thread::spawn(move || {
            let mcp = maild::api::http::mcp(&service);
            let served =
                maild::api::http::serve(mcp, service.api.clone(), address, &config, handle);
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(served)
                .unwrap();
            service.stop();
        });
        for _ in 0..400 {
            if std::net::TcpStream::connect(address).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let link = Link::Remote {
            host: address.to_string(),
            token: TOKEN.to_owned(),
            client: None,
        };
        (link, account, stopping)
    }

    #[test]
    fn a_file_dropped_on_a_remote_shell_leaves_with_its_message() {
        // La chaîne entière, par les fonctions que la fenêtre appelle : le fichier est lu ici,
        // déposé là-bas, désigné par son empreinte, et il est dans les octets de la file d'envoi.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path())
            .unwrap()
            .join("store");
        let (mut link, account, stopping) = daemon(&root);

        let path = camino::Utf8Path::from_path(dir.path())
            .unwrap()
            .join("relevé.bin");
        let content: Vec<u8> = (0..300_000_u32).map(|it| (it * 7 % 253) as u8).collect();
        std::fs::write(path.as_std_path(), &content).unwrap();

        let reply = serve(&mut link, Request::Attach { path, window: 4 });
        let Reply::Attached { window, attached } = reply else {
            panic!("{reply:?}");
        };
        assert_eq!((window, attached.size), (4, 300_000));
        // Le nom, jamais le chemin.
        assert_eq!(attached.filename, "relevé.bin");

        let sent = serve(
            &mut link,
            Request::Send(Box::new(Compose {
                account,
                to: "paul@exemple.invalid".to_owned(),
                subject: "avec sa pièce".to_owned(),
                text: "voici".to_owned(),
                attachments: vec![*attached],
                ..Compose::default()
            })),
        );
        assert!(matches!(sent, Reply::Queued(_)), "{sent:?}");

        let store = mailcore::Store::open(&root).unwrap();
        let queued = store.outbox().unwrap();
        assert_eq!(queued.len(), 1);
        let raw = store.blobs().read(queued[0].blob).unwrap();
        let (name, bytes) = mailcore::attachment_bytes(&raw, 0).unwrap();
        assert_eq!(name, "relevé.bin");
        assert!(bytes == content, "la pièce a changé en route");

        stopping.graceful_shutdown(Some(std::time::Duration::ZERO));
    }

    #[test]
    fn what_a_dead_service_could_not_take_comes_back_to_its_window() {
        // Rien n'écoute. Le brouillon revient entier : sa fenêtre est déjà fermée.
        let written = Compose {
            text: "trois paragraphes".to_owned(),
            window: 9,
            ..Compose::default()
        };
        let reply = serve(&mut remote(), Request::SaveDraft(Box::new(written)));
        let Reply::SaveFailed {
            draft, transport, ..
        } = reply
        else {
            panic!("{reply:?}");
        };
        assert_eq!(
            (draft.text.as_str(), draft.window),
            ("trois paragraphes", 9)
        );
        assert!(transport);

        // Une pièce qui échoue dit pour quelle fenêtre : sans ça, son bouton « Envoyer » resterait
        // grisé pour toujours.
        let part = Request::StagePart {
            id: 1,
            part: 0,
            window: 9,
        };
        let reply = serve(&mut remote(), part);
        assert!(
            matches!(reply, Reply::AttachFailed { window: 9, .. }),
            "{reply:?}"
        );
    }

    /// Un service d'avant, en HTTP : il répond « méthode inconnue » à tout, et compte les appels.
    fn old_service() -> (Link, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead as _, Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&calls);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(it) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = it.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let answer = serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"],
                    "error": {"code": -32601, "message": "méthode inconnue"},
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        let link = Link::Remote {
            host,
            token: TOKEN.to_owned(),
            client: None,
        };
        (link, calls)
    }

    fn archive_one(id: i64) -> crate::filing::Ask {
        use mailapi::filing::{FileParams, Item, Origin, Role, Target};
        crate::filing::Ask::File {
            gesture: 3,
            params: FileParams {
                items: vec![Item {
                    id,
                    from: Origin::Inboxes,
                }],
                to: Target::Role(Role::Archive),
                hold: true,
            },
        }
    }

    #[test]
    fn an_old_service_says_it_is_too_old_and_a_dead_one_is_asked_once() {
        use crate::filing::{Answer, OUTDATED};
        let (mut link, calls) = old_service();
        let Reply::Moves(Answer::Failed {
            message,
            transport,
            outdated,
            ..
        }) = serve(&mut link, Request::Moves(archive_one(1)))
        else {
            panic!("un service trop ancien n'a rien rangé")
        };
        assert!(outdated && !transport);
        assert_eq!(message, OUTDATED);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Une connexion fermée sans réponse : un échec de transport, jamais une seconde demande.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                use std::io::Read as _;
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.unwrap().read(&mut [0; 4096]);
            }
        });
        let mut link = Link::Remote {
            host,
            token: TOKEN.to_owned(),
            client: None,
        };
        let reply = serve(&mut link, Request::Moves(archive_one(1)));
        assert!(
            matches!(
                reply,
                Reply::Moves(Answer::Failed {
                    transport: true,
                    ..
                })
            ),
            "{reply:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_gesture_reaches_a_real_service_and_its_receipt_undoes_it() {
        use crate::filing::{Answer, Ask};
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let (mut link, account, stopping) = daemon(root);
        let message = {
            let store = mailcore::Store::open(root).unwrap();
            let writer = store.writer().unwrap();
            let account = mailcore::AccountId(account);
            let mut folders = Vec::new();
            for (path, kind) in [
                ("INBOX", mailcore::FolderKind::Inbox),
                ("Archives", mailcore::FolderKind::Archive),
            ] {
                let folder = writer.upsert_folder(account, path, kind).unwrap();
                writer
                    .set_sync_state(
                        folder,
                        &mailcore::SyncState {
                            remote_name: path.as_bytes().to_vec(),
                            uidvalidity: Some(7),
                            ..mailcore::SyncState::default()
                        },
                    )
                    .unwrap();
                folders.push(folder);
            }
            let (message, _) = writer
                .insert_message(&mailcore::store::write::NewMessage {
                    blob: mailcore::BlobHash::of(b"un"),
                    rfc822_id: None,
                    date: 1,
                    from_addr: "a@b.c",
                    from_name: None,
                    subject: "un",
                    size: 2,
                    has_attachments: false,
                })
                .unwrap();
            let flags = mailcore::MessageFlags::empty();
            writer.insert_ref(message, folders[0], 1, flags).unwrap();
            writer
                .record_copy(&mailcore::RemoteCopy {
                    folder: folders[0],
                    uid: 1,
                    message,
                    flags,
                    modseq: None,
                })
                .unwrap();
            writer.commit().unwrap();
            message.0
        };
        let Reply::Moves(Answer::Filed { gesture: 3, filed }) =
            serve(&mut link, Request::Moves(archive_one(message)))
        else {
            panic!("le geste n'est pas passé")
        };
        assert_eq!(filed.receipt.len(), 1);
        assert!(filed.hold > 0);
        let reply = serve(
            &mut link,
            Request::Moves(Ask::Undo {
                gesture: 3,
                receipt: filed.receipt,
            }),
        );
        let Reply::Moves(Answer::Undone { gesture: 3, undone }) = reply else {
            panic!("{reply:?}")
        };
        assert_eq!(undone.restored.len(), 1);
        stopping.graceful_shutdown(Some(std::time::Duration::ZERO));
    }

    #[test]
    fn a_form_without_a_server_is_refused_before_anything_is_written() {
        // Le premier refus est celui de la forme, avant le trousseau et avant le store : un
        // compte à moitié déclaré est ce que l'ordre « trousseau d'abord » cherche à éviter.
        let refusal = remote().declare_account(&AccountForm::new()).unwrap_err();
        assert!(refusal.contains("serveur"), "{refusal}");
    }

    /// Un message ouvert, absent ou refusé : le numéro de la demande revient avec chaque réponse.
    #[test]
    fn every_answer_to_an_opening_carries_its_number() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_images(&root);
        let (mut link, _, stopping) = daemon(&root);
        let open = |id, ask| Request::Open {
            id,
            remote_images: false,
            ask,
        };
        let found = serve(&mut link, open(id, 3));
        assert!(matches!(&found, Reply::Open { ask: 3, found } if found.is_some()));
        let gone = serve(&mut link, open(id + 1000, 4));
        assert!(
            matches!(&gone, Reply::Open { ask: 4, found } if found.is_none()),
            "{gone:?}"
        );
        // Le service peut encore répondre un instant à une connexion ouverte : c'est le jeton, sur une
        // connexion neuve, qui fait refuser.
        stopping.graceful_shutdown(Some(std::time::Duration::ZERO));
        if let Link::Remote { token, client, .. } = &mut link {
            *token = "faux".to_owned();
            *client = None;
        }
        let refused = serve(&mut link, open(id, 5));
        assert!(
            matches!(refused, Reply::OpenFailed { ask: 5, .. }),
            "{refused:?}"
        );
    }

    #[test]
    fn an_unknown_encryption_mode_is_refused_rather_than_downgraded() {
        // Aucun repli : se tromper de mode rétrograderait le chiffrement à l'insu de
        // l'utilisateur, ce qui est la règle du `CLAUDE.md` sur le serveur de soumission.
        let form = AccountForm {
            host: "imap.exemple.fr".to_owned(),
            username: "marie@exemple.fr".to_owned(),
            security: "aucun".to_owned(),
            ..AccountForm::new()
        };
        let refusal = remote().declare_account(&form).unwrap_err();
        assert!(refusal.contains("tls"), "{refusal}");
    }

    #[test]
    fn a_field_of_addresses_splits_on_commas_and_semicolons() {
        // Le point-virgule parce qu'Outlook sépare ainsi : un utilisateur qui colle une liste
        // venue d'un autre client la collerait telle quelle, et un champ non découpé partirait
        // comme **une seule** adresse — refusée par le démon, sans que la cause soit visible.
        assert_eq!(
            Compose::recipients("jean@x.fr, marie@y.fr; paul@z.fr"),
            vec!["jean@x.fr", "marie@y.fr", "paul@z.fr"]
        );
    }

    #[test]
    fn a_trailing_separator_is_not_an_empty_recipient() {
        // Une virgule finale est une frappe ordinaire — on vient d'ajouter une adresse et on
        // s'apprête à en taper une autre. La garder donnerait une adresse vide, donc un refus
        // du démon sur un formulaire qui a l'air correct.
        assert_eq!(Compose::recipients("jean@x.fr,"), vec!["jean@x.fr"]);
        assert_eq!(Compose::recipients("  ,  ; "), Vec::<String>::new());
        assert_eq!(Compose::recipients(""), Vec::<String>::new());
    }

    #[test]
    fn a_recipient_is_trimmed_but_never_otherwise_touched() {
        // **Le découpage ne valide pas.** La validation est chez le démon, qui écrit la commande
        // SMTP ; en faire une deuxième ici serait deux règles à tenir d'accord. Ce test fige la
        // limite : une adresse hostile passe le découpage **intacte**, et c'est le démon qui la
        // refuse — vérifié par `an_address_that_could_inject_a_command_is_refused…`.
        let hostile = "jean@x.fr\r\nRCPT TO:<ailleurs@y.fr>";
        assert_eq!(
            Compose::recipients(&format!("  {hostile}  ")),
            vec![hostile],
            "le découpage a modifié une adresse au lieu de la transmettre telle quelle"
        );
    }

    #[test]
    fn a_draft_with_only_a_blind_copy_is_sendable() {
        // Un message qui n'a **que** des copies cachées est un cas réel — une annonce à une
        // liste dont les destinataires ne doivent pas se voir. Le refuser serait une politesse
        // imposée.
        let it = Compose {
            bcc: "discret@x.fr".to_owned(),
            ..Compose::default()
        };
        assert!(it.is_sendable());
    }

    #[test]
    fn a_draft_without_any_recipient_is_not_sendable() {
        // Le contrôle négatif. Et le sujet et le corps n'y changent rien : un message sans
        // sujet est valide, un message sans destinataire n'a personne à qui aller.
        let it = Compose {
            subject: "un sujet".to_owned(),
            text: "un corps".to_owned(),
            ..Compose::default()
        };
        assert!(!it.is_sendable());

        let whitespace = Compose {
            to: "   ".to_owned(),
            cc: " , ".to_owned(),
            ..Compose::default()
        };
        assert!(!whitespace.is_sendable());
    }

    /// Un message à trois pièces, rangé dans un store neuf. La deuxième se lit comme la première à
    /// qui se tromperait de rang ; la troisième pèse vraiment.
    fn message_with_parts(root: &camino::Utf8Path) -> i64 {
        let heavy = "0123456789abcdef\r\n".repeat(200_000);
        let raw = format!(
            "From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/mixed; boundary=\"f\"\r\n\r\n\
             --f\r\nContent-Type: text/plain\r\n\r\nLe corps.\r\n\
             --f\r\nContent-Type: application/pdf; name=\"un.pdf\"\r\n\
             Content-Disposition: attachment; filename=\"un.pdf\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\ndW4=\r\n\
             --f\r\nContent-Type: image/png; name=\"../deux.txt\"\r\n\
             Content-Disposition: attachment; filename=\"../deux.txt\"\r\n\
             Content-Transfer-Encoding: base64\r\n\r\nZGV1eA==\r\n\
             --f\r\nContent-Type: application/octet-stream; name=\"lourd.bin\"\r\n\
             Content-Disposition: attachment; filename=\"lourd.bin\"\r\n\r\n{heavy}\r\n--f--\r\n"
        );
        store_message(root, raw.as_bytes())
    }

    /// Range un message dans un store, neuf ou non.
    fn store_message(root: &camino::Utf8Path, raw: &[u8]) -> i64 {
        let store = mailcore::Store::open(root).unwrap();
        let blob = store.blobs().put(raw).unwrap().hash;
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("mbox", "local").unwrap();
        let folder = writer
            .upsert_folder(account, "INBOX", mailcore::FolderKind::Inbox)
            .unwrap();
        let (id, _) = writer
            .insert_message(&mailcore::NewMessage {
                blob,
                rfc822_id: Some("<pieces@exemple.invalid>"),
                date: 1_757_000_000,
                from_addr: "a@exemple.invalid",
                from_name: None,
                subject: "pièces",
                size: raw.len() as u64,
                has_attachments: true,
            })
            .unwrap();
        writer
            .insert_ref(id, folder, 1_757_000_000, mailcore::MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        id.0
    }

    fn preview(id: i64, part: usize) -> Order {
        Order::Preview {
            id,
            part,
            name: Some("../deux.txt".to_owned()),
        }
    }

    /// Ne borne qu'un blocage. Vingt secondes ne suffisaient pas : sous une forte charge de fichiers,
    /// Windows retient l'écriture de la marque du Web (`pieces::save`) — vingt et une secondes
    /// relevées, contre deux au pire pour la lecture par le démon.
    pub(crate) const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

    /// Le même scénario sur une origine : lire, enregistrer deux fois, demander l'absent.
    fn a_part_comes_back(origin: Origin, id: i64) {
        let dir = tempfile::tempdir().unwrap();
        let downloads = dir.path().to_owned();
        let (outbox, fetched) = std::sync::mpsc::channel();
        let fetcher = Fetcher::new(
            origin,
            std::sync::Arc::default(),
            outbox,
            move || Some(downloads.clone()),
            || {},
        );
        let next = || -> Fetched { fetched.recv_timeout(PATIENCE).unwrap() };

        fetcher.ask(preview(id, 1));
        let it = next();
        assert_eq!((it.id, it.part), (id, Some(1)));
        let Outcome::Read(piece) = it.outcome else {
            panic!("{it:?}");
        };
        assert_eq!(*piece.bytes.0, b"deux");
        assert_eq!(piece.text.as_ref().unwrap().text, "deux");
        // Ni le contenu ni le nom dans ce qu'un journal recopierait.
        let said = format!("{piece:?}");
        assert!(said.contains("PartBytes(4 octets)"), "{said}");

        for (known, expected) in [(None, "deux.txt"), (Some(piece.bytes), "deux (2).txt")] {
            fetcher.ask(Order::Save {
                id,
                part: 1,
                name: Some("../deux.txt".to_owned()),
                known,
            });
            let Outcome::Saved(saved) = next().outcome else {
                panic!("non enregistrée");
            };
            assert_eq!(saved.path, dir.path().join(expected));
            assert_eq!(std::fs::read(&saved.path).unwrap(), b"deux");
        }

        fetcher.ask(preview(id, 9));
        let it = next();
        assert_eq!((it.id, it.part), (id, Some(9)));
        assert!(
            matches!(
                it.outcome,
                Outcome::Failed {
                    reason: Reason::Missing,
                    saving: false,
                    ..
                }
            ),
            "{it:?}"
        );
    }

    #[test]
    fn a_part_comes_back_from_a_remote_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_parts(&root);
        let (link, _, stopping) = daemon(&root);
        let Link::Remote { host, token, .. } = link else {
            panic!("lien distant attendu");
        };
        a_part_comes_back(Origin::Remote { host, token }, id);
        stopping.graceful_shutdown(Some(std::time::Duration::ZERO));
    }

    #[test]
    fn a_part_comes_back_from_the_embedded_service() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_parts(&root);
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        a_part_comes_back(Origin::Embedded(service.api.clone()), id);
        service.stop();
    }

    /// Un démon qui accepte tout et ne répond rien, et le nombre de connexions reçues.
    fn mute() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&seen);
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.push(stream);
                counted.fetch_add(1, Ordering::SeqCst);
            }
        });
        (host, seen)
    }

    #[test]
    fn stuck_downloads_are_bounded_deduplicated_and_can_be_given_up() {
        use std::sync::atomic::Ordering;
        let (host, seen) = mute();
        let token = TOKEN.to_owned();
        let (outbox, fetched) = std::sync::mpsc::channel();
        let fetcher = Fetcher::new(
            Origin::Remote { host, token },
            std::sync::Arc::default(),
            outbox,
            || None,
            || {},
        );
        // Cinq pièces, chacune demandée deux fois.
        for part in 0..5 {
            fetcher.ask(preview(1, part));
            fetcher.ask(preview(1, part));
        }
        for _ in 0..12_000 {
            if seen.load(Ordering::SeqCst) >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(seen.load(Ordering::SeqCst), 2, "deux à la fois, pas plus");

        // De la dernière à la première : celles qui attendent partent avant d'avoir commencé.
        for part in (0..5).rev() {
            fetcher.cancel(1, Some(part));
        }
        let mut stopped: Vec<usize> = (0..5)
            .map(|_| {
                let it = fetched.recv_timeout(PATIENCE).unwrap();
                assert!(
                    matches!(
                        it.outcome,
                        Outcome::Failed {
                            reason: Reason::Cancelled,
                            ..
                        }
                    ),
                    "{it:?}"
                );
                it.part.unwrap()
            })
            .collect();
        stopped.sort_unstable();
        assert_eq!(stopped, [0, 1, 2, 3, 4]);
        assert_eq!(seen.load(Ordering::SeqCst), 2, "une annulée est partie");
    }

    #[test]
    fn a_stuck_download_does_not_hold_the_reading_thread() {
        // Deux pièces qui n'arriveront jamais, puis une demande ordinaire : elle est servie tout de
        // suite. C'est la règle du fil du service, et le démon muet est le pire des réseaux.
        let (host, seen) = mute();
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let (parts, _fetched) = std::sync::mpsc::channel();
        let token = TOKEN.to_owned();
        let fetcher = Fetcher::new(
            Origin::Remote { host, token },
            std::sync::Arc::default(),
            parts,
            || None,
            || {},
        );
        let (requests, inbox) = std::sync::mpsc::channel();
        let (outbox, replies) = std::sync::mpsc::channel();
        let (link, _other) = Link::pair(super::Backend::Embedded(service.into()));
        let serving = std::thread::spawn(move || {
            super::interactive(link, &fetcher, &inbox, &outbox, &std::sync::Arc::default());
        });

        for part in 0..3 {
            requests.send(Request::FetchPart(preview(1, part))).unwrap();
        }
        requests.send(Request::Folders).unwrap();
        let reply = replies
            .recv_timeout(std::time::Duration::from_secs(120))
            .unwrap();
        assert!(matches!(reply, Reply::Folders(_)), "{reply:?}");
        // Le contrôle : les pièces sont bien en route, et pas oubliées.
        for _ in 0..12_000 {
            if seen.load(std::sync::atomic::Ordering::SeqCst) == 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        drop(requests);
        serving.join().unwrap();
    }

    /// Le disque retient une pièce, puis un envoi : la coquille continue de lire. Relevé le
    /// 2026-12-22 — la liste et les messages attendaient deux minutes derrière « Envoyer ».
    #[test]
    fn a_slow_disk_holds_neither_the_lists_nor_the_messages() {
        let dir = tempfile::tempdir().unwrap();
        let dir = camino::Utf8Path::from_path(dir.path()).unwrap();
        let root = dir.join("store");
        let account = sending_account(&root);
        let message = message_with_parts(&root);
        let path = dir.join("relevé.bin");
        std::fs::write(path.as_std_path(), b"un contenu neuf").unwrap();
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let worker = Worker::start(
            super::Backend::Embedded(service.into()),
            std::sync::Arc::default(),
        );
        // L'abonnement parle aussi : seules les réponses attendues comptent.
        let next = |wanted: fn(&Reply) -> bool| loop {
            let reply = worker.replies.recv_timeout(PATIENCE).unwrap();
            assert!(!matches!(reply, Reply::Failed { .. }), "{reply:?}");
            if wanted(&reply) {
                break reply;
            }
        };
        let written = |it: &Reply| matches!(it, Reply::Attached { .. } | Reply::Queued(_));

        let send = Request::Send(Box::new(Compose {
            account,
            to: "paul@exemple.invalid".to_owned(),
            text: "voici".to_owned(),
            ..Compose::default()
        }));
        for request in [Request::Attach { path, window: 1 }, send] {
            let disk = Stall::new(&root);
            worker.ask(request);
            for _ in 0..12_000 {
                if disk.reached() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(disk.reached(), "rien n'est arrivé au disque");

            worker.ask(Request::Folders);
            worker.ask(Request::Open {
                id: message,
                remote_images: false,
                ask: 1,
            });
            next(|it| {
                assert!(!matches!(it, Reply::Attached { .. } | Reply::Queued(_)));
                matches!(it, Reply::Folders(_))
            });
            next(|it| {
                assert!(!matches!(it, Reply::Attached { .. } | Reply::Queued(_)));
                matches!(it, Reply::Open { .. })
            });
            drop(disk);
            next(written);
        }
        let store = mailcore::Store::open(&root).unwrap();
        assert_eq!(store.outbox().unwrap().len(), 1);
    }

    /// `main` garde le service pour l'arrêter fenêtre fermée : les fils le tiennent encore, et une
    /// lecture en route aboutit.
    #[test]
    fn the_service_kept_aside_stops_under_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let service: std::sync::Arc<_> =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled())
                .unwrap()
                .into();
        let backend = super::Backend::Embedded(std::sync::Arc::clone(&service));
        let worker = Worker::start(backend, std::sync::Arc::default());
        let (stopped, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            service.stop();
            stopped.send(()).unwrap();
        });
        done.recv_timeout(PATIENCE).unwrap();
        worker.ask(Request::Folders);
        // L'index finit de s'ouvrir quand il veut, et ça s'annonce.
        let mut reply = Reply::Changed;
        while matches!(reply, Reply::Changed) {
            reply = worker.replies.recv_timeout(PATIENCE).unwrap();
        }
        assert!(matches!(reply, Reply::Folders(_)), "{reply:?}");
    }

    #[test]
    fn a_backend_never_writes_its_token() {
        let (host, token) = ("exemple.invalid".to_owned(), TOKEN.to_owned());
        let written = format!("{:?}", super::Backend::Remote { host, token });
        assert!(written.contains("exemple.invalid"), "{written}");
        assert!(!written.contains(TOKEN), "{written}");
    }

    #[test]
    fn the_worker_hands_parts_over_on_their_own_channel() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_parts(&root);
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let backend = super::Backend::Embedded(service.into());
        let worker = Worker::start(backend, std::sync::Arc::default());
        worker.ask(Request::FetchPart(preview(id, 2)));
        let started = std::time::Instant::now();
        let found = loop {
            if let Some(found) = worker.fetched().pop() {
                break found;
            }
            assert!(started.elapsed() < PATIENCE, "rien n'est revenu");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let Outcome::Read(piece) = found.outcome else {
            panic!("{found:?}");
        };
        assert_eq!(piece.bytes.0.len(), 18 * 200_000);
    }

    /// Un message dont le corps montre deux images embarquées, une pièce qui n'en est pas une, et
    /// une qui n'existe pas.
    fn message_with_images(root: &camino::Utf8Path) -> i64 {
        let part = |headers: &str, body: &str| {
            format!(
                "--f\r\nContent-Type: image/png\r\n{headers}\
                 Content-Transfer-Encoding: base64\r\n\r\n{body}\r\n"
            )
        };
        // Deux débuts de PNG, qui diffèrent par leur dernier octet.
        let raw = [
            "From: a@exemple.invalid\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/related; boundary=\"f\"\r\n\r\n\
             --f\r\nContent-Type: text/html\r\n\r\n\
             <img src=\"cid:deux\"><img src=\"cid:un\"><img src=\"cid:faux\"><img src=\"cid:rien\">\r\n"
                .to_owned(),
            part("", "iVBORw0KGgox"),
            part("Content-ID: <un>\r\n", "iVBORw0KGgoy"),
            part("Content-ID: <faux>\r\n", "TVqQAA=="),
            part("Content-ID: <deux>\r\n", "iVBORw0KGgoz"),
            "--f--\r\n".to_owned(),
        ]
        .concat();
        store_message(root, raw.as_bytes())
    }

    #[test]
    fn the_images_of_a_body_come_back_together_under_their_ranks() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_images(&root);
        let (mut link, _, stopping) = daemon(&root);

        // La demande que la fenêtre fait : le corps garde ses `cid:`, et `inline` les nomme.
        let open = Request::Open {
            id,
            remote_images: false,
            ask: 7,
        };
        let Reply::Open { ask: 7, found } = serve(&mut link, open) else {
            panic!("message non ouvert");
        };
        let opened = found.unwrap();
        let wanted: Vec<(usize, &str)> =
            opened.inline.iter().map(|it| (it.part, &*it.cid)).collect();
        assert_eq!(wanted, [(3, "deux"), (1, "un"), (2, "faux")]);

        let Link::Remote { host, token, .. } = link else {
            panic!("lien distant attendu");
        };
        let remote = Origin::Remote { host, token };
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        for origin in [remote, Origin::Embedded(service.api.clone())] {
            let (outbox, fetched) = std::sync::mpsc::channel();
            let fetcher = Fetcher::new(origin, std::sync::Arc::default(), outbox, || None, || {});
            fetcher.ask(Order::Inline {
                id,
                wanted: opened.inline.clone(),
            });
            let it = fetched.recv_timeout(PATIENCE).unwrap();
            assert_eq!((it.id, it.part), (id, None));
            let Outcome::Inline { images, missing } = it.outcome else {
                panic!("{it:?}");
            };
            let found: Vec<(&str, Option<&u8>)> = images
                .iter()
                .map(|it| (&*it.cid, it.bytes.0.last()))
                .collect();
            // Le programme déguisé en image n'est pas remis au rendu.
            assert_eq!(found, [("deux", Some(&b'3')), ("un", Some(&b'2'))]);
            assert_eq!(missing, 1);
        }
        service.stop();
        stopping.graceful_shutdown(Some(std::time::Duration::ZERO));
    }

    #[test]
    fn a_stuck_write_holds_neither_the_previews_nor_the_order_of_the_saves() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().join("s");
        let id = message_with_parts(&root);
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        let downloads = dir.path().join("recus");
        std::fs::create_dir(&downloads).unwrap();
        // Chaque écriture attend un feu vert, sur le fil même qui écrit : Windows qui la retient.
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let gate = std::sync::Mutex::new(gate);
        let at_work = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (outbox, fetched) = std::sync::mpsc::channel();
        let fetcher = Fetcher::new(
            Origin::Embedded(service.api.clone()),
            std::sync::Arc::default(),
            outbox,
            {
                let at_work = std::sync::Arc::clone(&at_work);
                move || {
                    at_work.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    gate.lock().unwrap().recv().ok()?;
                    Some(downloads.clone())
                }
            },
            || {},
        );
        // Plus d'enregistrements que de fils de lecture.
        for part in [2, 0, 1] {
            fetcher.ask(Order::Save {
                id,
                part,
                name: Some(format!("{part}.bin")),
                known: None,
            });
        }
        let started = std::time::Instant::now();
        while at_work.load(std::sync::atomic::Ordering::SeqCst) == 0 {
            assert!(started.elapsed() < PATIENCE, "aucune écriture");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // Quitter la pièce n'arrête pas son enregistrement, même en attente.
        fetcher.cancel(id, Some(1));

        for part in 0..3 {
            fetcher.ask(preview(id, part));
            let it = fetched
                .recv_timeout(std::time::Duration::from_secs(120))
                .unwrap_or_else(|_| panic!("l'aperçu attend l'écriture"));
            assert_eq!(it.part, Some(part));
            assert!(matches!(it.outcome, Outcome::Read(_)), "{it:?}");
        }
        // Une écriture à la fois, et aucune n'a fini : ce qu'on vient de voir l'a bien précédée.
        assert_eq!(at_work.load(std::sync::atomic::Ordering::SeqCst), 1);

        for part in [2, 0, 1] {
            go.send(()).unwrap();
            let it = fetched.recv_timeout(PATIENCE).unwrap();
            assert_eq!(it.part, Some(part), "dans l'ordre demandé");
            assert!(matches!(it.outcome, Outcome::Saved(_)), "{it:?}");
        }
        service.stop();
    }

    /// « Enregistrer » une pièce jamais lue commence par la lire, sous la forme d'un aperçu.
    #[test]
    fn leaving_a_message_does_not_stop_a_piece_being_read() {
        let (host, _) = mute();
        let token = TOKEN.to_owned();
        let (outbox, fetched) = std::sync::mpsc::channel();
        let fetcher = Fetcher::new(
            Origin::Remote { host, token },
            std::sync::Arc::default(),
            outbox,
            || None,
            || {},
        );
        fetcher.ask(preview(1, 0));
        fetcher.cancel(1, None);
        let quiet = fetched.recv_timeout(std::time::Duration::from_millis(700));
        assert!(quiet.is_err(), "arrêtée sans un mot : {quiet:?}");
        // Le contrôle : nommée, elle s'arrête.
        fetcher.cancel(1, Some(0));
        assert_eq!(fetched.recv_timeout(PATIENCE).unwrap().part, Some(0));
    }

    /// Un démon qui répond à chaque méthode par ce que rend `answer` : `result` ou `error`.
    fn answering(answer: impl Fn(&str) -> serde_json::Value + Send + 'static) -> Link {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut stream = BufReader::new(listener.accept().unwrap().0);
            loop {
                let (mut size, mut line) = (0, String::new());
                while stream.read_line(&mut line).unwrap_or(0) > 2 {
                    if let Some(it) = line.to_lowercase().strip_prefix("content-length:") {
                        size = it.trim().parse().unwrap();
                    }
                    line.clear();
                }
                let mut body = vec![0; size];
                stream.read_exact(&mut body).unwrap();
                let Ok(call) = serde_json::from_slice::<serde_json::Value>(&body) else {
                    return;
                };
                let mut said = answer(call["method"].as_str().unwrap());
                said["jsonrpc"] = "2.0".into();
                said["id"] = call["id"].clone();
                let body = said.to_string();
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                stream
                    .get_mut()
                    .write_all((head + &body).as_bytes())
                    .unwrap();
            }
        });
        Link::Remote {
            host,
            token: TOKEN.to_owned(),
            client: None,
        }
    }

    /// Le service a répondu « fait » sous une forme inconnue : ce n'est ni un échec, ni une panne.
    #[test]
    fn an_unreadable_answer_to_a_send_is_neither_done_nor_failed() {
        let compose = super::Compose {
            account: 1,
            to: "b@exemple.invalid".to_owned(),
            ..super::Compose::default()
        };
        for request in [
            Request::Send(Box::new(compose)),
            Request::Cancel { id: 1 },
            Request::Moves(archive_one(1)),
        ] {
            let mut link = answering(|_| serde_json::json!({"result": {"queued": "autrement"}}));
            let reply = super::serve(&mut link, request.clone());
            let said = match &reply {
                Reply::Unsure { .. } => !matches!(request, Request::Moves(_)),
                Reply::Moves(crate::filing::Answer::Failed {
                    unread, transport, ..
                }) => *unread && !*transport,
                _ => false,
            };
            assert!(said, "{request:?} : {reply:?}");

            // Le contrôle : un refus reste un refus, rien n'a été fait.
            let mut link =
                answering(|_| serde_json::json!({"error": {"code": -32_602, "message": "non"}}));
            let reply = super::serve(&mut link, request.clone());
            let refused = matches!(
                reply,
                Reply::Failed {
                    transport: false,
                    ..
                } | Reply::Moves(crate::filing::Answer::Failed {
                    unread: false,
                    transport: false,
                    ..
                })
            );
            assert!(refused, "{request:?} : {reply:?}");
        }
    }

    /// Seul « méthode inconnue » dit que le service est trop ancien pour réunir les boîtes.
    #[test]
    fn only_a_service_that_does_not_know_the_method_loses_the_joined_inbox() {
        for (code, ancient) in [(-32_601, true), (-32_603, false), (-32_602, false)] {
            let mut link = answering(move |method| {
                let inbox = |id: i64| {
                    serde_json::json!({"id": id, "account": format!("compte-{id}"),
                        "account_id": id, "path": "INBOX", "kind": "inbox", "total": 1, "unread": 0})
                };
                match method {
                    "folders.list" => serde_json::json!({"result": [inbox(4), inbox(6)]}),
                    "messages.inbox" => {
                        serde_json::json!({"error": {"code": code, "message": "non"}})
                    }
                    _ => serde_json::json!({"result": {"rows": [], "next": null, "revision": ""}}),
                }
            });
            let page = Request::Page {
                folder: super::HOME,
                after: None,
                limit: 10,
            };
            match super::serve(&mut link, page) {
                Reply::HomeUnknown => assert!(ancient, "{code}"),
                Reply::Failed {
                    what: "page",
                    transport: false,
                    ..
                } => assert!(!ancient, "{code}"),
                other => panic!("{other:?}"),
            }
            match super::serve(&mut link, Request::JoinedInbox) {
                Reply::HomeUnknown => assert!(ancient, "{code}"),
                Reply::HomeKnown => assert!(!ancient, "{code}"),
                other => panic!("{other:?}"),
            }
            match super::serve(&mut link, Request::Bootstrap { limit: 10 }) {
                Reply::Bootstrap { folder: 4, .. } => assert!(ancient, "{code}"),
                Reply::Folders(found) => assert!(!ancient && found.len() == 2, "{code}"),
                other => panic!("{other:?}"),
            }
        }
    }

    /// Un démon qui dit la révision 1, coupe, puis dit la révision 2 et ne bouge plus.
    #[test]
    fn what_moved_during_an_outage_is_announced_when_the_service_returns() {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let mut cut = false;
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let mut stream = BufReader::new(stream.unwrap());
                loop {
                    let mut size = 0;
                    let mut line = String::new();
                    while stream.read_line(&mut line).unwrap_or(0) > 2 {
                        if let Some(it) = line.to_lowercase().strip_prefix("content-length:") {
                            size = it.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    let mut body = vec![0; size];
                    stream.read_exact(&mut body).unwrap();
                    let Ok(call) = serde_json::from_slice::<serde_json::Value>(&body) else {
                        break;
                    };
                    if call["method"] == "store.wait" {
                        // La première attente se coupe ; la seconde n'aura jamais de réponse.
                        if std::mem::replace(&mut cut, true) {
                            held.push(stream);
                        }
                        break;
                    }
                    let revision = if cut { "2" } else { "1" };
                    let body = serde_json::json!({"jsonrpc": "2.0", "id": call["id"],
                        "result": {"revision": revision}})
                    .to_string();
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    stream
                        .get_mut()
                        .write_all((head + &body).as_bytes())
                        .unwrap();
                }
            }
        });
        let link = Link::Remote {
            host,
            token: TOKEN.to_owned(),
            client: None,
        };
        let (outbox, replies) = std::sync::mpsc::channel();
        std::thread::spawn(move || super::subscribe(link, &outbox, &std::sync::Arc::default()));
        let next = || replies.recv_timeout(std::time::Duration::from_secs(120));
        assert!(matches!(
            next(),
            Ok(Reply::Failed {
                transport: true,
                ..
            })
        ));
        // Tout de suite, pas au bout d'une attente ; et ce qui a bougé se relit.
        assert!(matches!(next(), Ok(Reply::Online)));
        assert!(matches!(next(), Ok(Reply::Changed)));
    }

    #[test]
    fn leaving_a_message_stops_its_images_and_not_its_saves() {
        let (host, seen) = mute();
        let token = TOKEN.to_owned();
        let (outbox, fetched) = std::sync::mpsc::channel();
        let fetcher = Fetcher::new(
            Origin::Remote { host, token },
            std::sync::Arc::default(),
            outbox,
            || None,
            || {},
        );
        let wanted = (0..5)
            .map(|part| crate::pieces::InlineWanted {
                part,
                cid: part.to_string(),
            })
            .collect();
        fetcher.ask(Order::Inline { id: 1, wanted });
        fetcher.ask(Order::Save {
            id: 1,
            part: 0,
            name: None,
            known: None,
        });
        // Trois images à la fois et l'enregistrement.
        for _ in 0..500 {
            if seen.load(std::sync::atomic::Ordering::SeqCst) >= 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        fetcher.cancel(1, None);
        let it = fetched.recv_timeout(PATIENCE).unwrap();
        assert_eq!(it.part, None);
        assert!(
            matches!(
                it.outcome,
                Outcome::Failed {
                    reason: Reason::Cancelled,
                    ..
                }
            ),
            "{it:?}"
        );
        let quiet = fetched.recv_timeout(std::time::Duration::from_millis(500));
        assert!(quiet.is_err(), "l'enregistrement a été arrêté : {quiet:?}");
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 4);
    }
}
