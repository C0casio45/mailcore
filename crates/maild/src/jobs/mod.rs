//! Les jobs de fond : import, indexation, threading. Et plus tard sync et embeddings.
//!
//! Règle 3 du `CLAUDE.md` : toute tâche longue écrit dans le store, et l'UI observe le
//! store. Un job qui met vingt minutes n'a aucun effet sur la fluidité de l'interface, parce
//! que l'interface ne l'attend pas — elle regarde ce qui est déjà écrit.
//!
//! ## Ce que ce module change au démon
//!
//! Jusqu'ici le démon ne savait que lire : importer ou réindexer voulait dire aller taper
//! `mail import` **sur la machine du démon**. Dans le déploiement de référence — démon sur
//! une machine dédiée, clients ailleurs — ça veut dire ouvrir un shell distant pour la
//! première action que tout utilisateur fait. Une UI ne pouvait pas proposer « importer mon
//! profil Thunderbird ».
//!
//! ## Un fil dédié, pas le runtime
//!
//! Un import prend quatre minutes et `mailcore` est synchrone. Le poser sur le pool bloquant
//! de tokio immobiliserait un de ses fils pendant tout ce temps, en concurrence avec les
//! lectures qui servent l'interface. Un fil du système d'exploitation dédié coûte quelques
//! kilo-octets de pile et rend le raisonnement trivial : **un seul job à la fois, toujours,
//! par construction**.
//!
//! Cette sérialisation n'est pas qu'une commodité. SQLite n'a qu'un écrivain ; deux imports
//! concurrents passeraient leur temps à se disputer le verrou, et une indexation qui tourne
//! pendant un import indexerait un store en mouvement.
//!
//! ## Pendant qu'un job tourne, l'interface continue de lire
//!
//! Le job ouvre **son propre** [`mailcore::Store`], donc sa propre connexion SQLite. La
//! boîte que servent l'API et MCP reste ouverte et lisible : le mode WAL autorise un
//! écrivain et des lecteurs en même temps. C'est ce qui rend la règle 3 vraie plutôt que
//! souhaitée.
//!
//! Effet de bord utile : parce que le job écrit depuis une autre connexion, `PRAGMA
//! data_version` change pour les lecteurs, donc la révision du store change, donc
//! `store.wait` réveille les clients tout seul. Le mécanisme d'abonnement de l'étape 7
//! marche pour les jobs sans qu'on ait rien ajouté.
//!
//! ## Ce qu'un client peut demander, et ce qu'il ne peut pas
//!
//! **Un client ne nomme jamais un chemin.** Les profils importables sont déclarés par
//! l'opérateur au démarrage (`maild --profile <chemin>`, répétable) ; un client les désigne
//! par leur rang. Voir [`Sources`] pour le raisonnement — c'est la différence entre exposer
//! une commande d'import et offrir à quiconque détient le jeton la lecture de n'importe quel
//! fichier de la machine du démon.

use std::cell::RefCell;
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use mailapi::dto::{AccountFate, Fate};
use mailcore::{Mailbox, Progress, Store};
use mailimport::import::{ImportOptions, import_profile};

/// Nombre de jobs terminés conservés dans le registre.
///
/// Assez pour qu'un client qui interroge après coup retrouve le bilan de ce qu'il a lancé,
/// assez peu pour qu'un démon qui tourne des mois ne garde pas un historique sans fin en
/// mémoire. Les jobs en attente et en cours ne sont jamais évincés.
const HISTORY: usize = 32;

/// Ce qu'un job fait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Importe un profil déclaré par l'opérateur, désigné par son rang.
    Import {
        /// Le rang dans [`Sources`].
        source: usize,
        /// Tout lire et tout compter sans rien écrire.
        dry_run: bool,
        /// Importer aussi les comptes de flux RSS.
        include_feeds: bool,
        /// Importer aussi les répertoires de comptes non déclarés dans `prefs.js`.
        include_orphans: bool,
    },
    /// Reconstruit l'index plein texte.
    Index,
    /// Mettre en service l'index plein texte construit à côté de l'ancien. Demandé par
    /// [`crate::improve`] ; le travail long est fait avant, hors de la file.
    Upgrade,
    /// Reconstruit les fils de discussion.
    Thread,
    /// Reconstruit le carnet d'adresses depuis le corpus.
    ///
    /// Un job, comme l'indexation, et pour la même raison : c'est un parcours des en-têtes de
    /// tous les messages. Sur le corpus réel, ça se compte en minutes.
    Contacts,
    /// Synchronise les comptes IMAP actifs.
    ///
    /// ## Pourquoi c'est un job et pas une méthode d'API
    ///
    /// Une synchronisation dure des minutes et écrit dans le store. La servir en synchrone
    /// tiendrait le verrou de la boîte pendant tout ce temps — la règle 3 du `CLAUDE.md`
    /// interdit qu'une interface attende ça, et le mécanisme des jobs existe exactement pour
    /// ce cas.
    ///
    /// ## Le secret vient du trousseau **de la machine du démon**
    ///
    /// C'est le démon qui se connecte au serveur IMAP, donc c'est son trousseau qui doit
    /// porter les secrets. `mail account add` refuse `--daemon` pour cette raison : déclarer
    /// le compte depuis un poste client rangerait le secret dans le mauvais trousseau, et la
    /// synchronisation échouerait ici sur un secret introuvable.
    ///
    /// **Conséquence à connaître pour le déploiement de référence** : un démon sur une machine
    /// dédiée a besoin d'un trousseau accessible sur cette machine. Une session Linux sans
    /// Secret Service fait échouer le job avec un message qui le dit. `docs/PRIVACY.md` §7
    /// interdit l'alternative — un secret dans un fichier de configuration ou une variable
    /// d'environnement — donc ce n'est pas une limitation à contourner, c'est une contrainte à
    /// satisfaire.
    Sync {
        /// Ne synchroniser que ce compte. `None` pour tous les comptes actifs.
        account: Option<i64>,
    },
    /// Met l'index plein texte à jour des messages que la lecture des PDF a remis — depuis le
    /// 2026-10-20.
    ///
    /// **Pas lançable par un client** : c'est la passe de fond qui le met en file, par
    /// [`Jobs::follow`], et jamais deux à la fois. Un job, et pas un travail de la passe de fond,
    /// parce que l'index n'a qu'un écrivain et que les jobs sont ce qui le sérialise.
    Follow,
    /// Applique un filtre à toute la boîte de réception de son compte — depuis le 2026-12-10.
    ///
    /// Un job, et pas une méthode servie en ligne : une condition sur les destinataires lit les
    /// en-têtes de chaque message, et le banc `measure-filters` y passe plusieurs secondes sur
    /// une boîte de trente mille. Servi sous le verrou de la boîte, c'était autant de secondes
    /// sans une page ni un message pour tous les clients — la règle 3. Mis en file par
    /// `filters.apply` seulement, jamais par `jobs.start`. Le bilan chiffré revient dans
    /// [`Snapshot::filter`] ; à blanc, rien n'est écrit. Sinon, ce qui a été mis en file est
    /// poussé dans le même job, par une synchronisation du compte.
    FilterApply {
        /// Le filtre.
        filter: i64,
        /// Compter sans rien écrire.
        dry_run: bool,
    },
    /// Compte ce qu'un filtre **pas encore écrit** prendrait dans la boîte de réception — depuis
    /// le 2026-12-10, pour qui doit décider de l'écrire. Ne peut rien écrire : le brouillon n'est
    /// pas un filtre, et la mise en file n'est demandée qu'à blanc
    /// (`mailcore::filters::count_draft`).
    ///
    /// Le brouillon n'est **pas** dans le genre du job : il voyagerait dans chaque instantané, donc
    /// dans `jobs.list`, et ses valeurs sont des adresses. Il est rangé à part dans l'entrée
    /// ([`Draft`]), pris au démarrage, et jamais rendu. Mis en file par `filters.count` seulement.
    FilterCount,
}

/// Le brouillon d'un [`Kind::FilterCount`]. Son `Debug` ne dit que sa forme : une valeur de
/// condition est une adresse, et un `{:?}` finit toujours par atteindre un journal.
#[derive(Clone)]
pub struct Draft(pub mailcore::store::filters::FilterSpec);

impl std::fmt::Debug for Draft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Draft")
            .field("account", &self.0.account.0)
            .field("conditions", &self.0.conditions.len())
            .finish_non_exhaustive()
    }
}

impl Kind {
    /// L'étiquette du job, telle qu'elle sort dans l'API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Import { .. } => "import",
            Self::Index | Self::Upgrade => "index",
            Self::Thread => "thread",
            Self::Contacts => "contacts",
            Self::Sync { .. } => "sync",
            Self::Follow => "follow",
            Self::FilterApply { .. } | Self::FilterCount => "filter",
        }
    }
}

/// Où en est un job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Accepté, en attente du fil de travail.
    Queued,
    /// En cours.
    Running,
    /// Terminé normalement.
    Done,
    /// Arrêté à la demande. Ce qui était écrit reste écrit.
    Cancelled,
    /// Terminé en erreur.
    Failed,
}

impl State {
    /// L'étiquette de l'état, telle qu'elle sort dans l'API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Vrai si plus rien ne bougera.
    #[must_use]
    pub const fn is_final(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled | Self::Failed)
    }
}

/// L'instantané d'un job, tel qu'un client le voit.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// L'identifiant rendu par `jobs.start`.
    pub id: u64,
    /// Ce que le job fait.
    pub kind: Kind,
    /// Où il en est.
    pub state: State,
    /// Unités faites, dans l'unité du job — des octets pour l'import, des messages sinon.
    pub done: u64,
    /// Unités prévues. `0` tant que le job ne le sait pas.
    pub total: u64,
    /// Le bilan en fin de course, ou la raison de l'échec.
    ///
    /// **Jamais un chemin de fichier ni un fragment de message** : ce texte traverse le
    /// réseau et finit dans l'interface d'un client (`docs/PRIVACY.md`, §8).
    pub message: Option<String>,
    /// Instant de mise en file, en secondes Unix.
    pub queued_at: i64,
    /// Instant de fin, en secondes Unix. Absent tant que le job n'est pas terminé.
    pub finished_at: Option<i64>,
    /// Le bilan chiffré d'un [`Kind::FilterApply`] fini. Absent pour tout autre job.
    pub filter: Option<mailapi::dto::FilterApplied>,
    /// Le sort de chaque compte d'un [`Kind::Sync`] fini. Vide pour tout autre job.
    pub accounts: Vec<AccountFate>,
}

/// Les profils que l'opérateur autorise à importer.
///
/// ## Pourquoi un client ne donne pas de chemin
///
/// `jobs.start` est la première méthode de l'API qui **écrit**. Laisser un client passer un
/// chemin arbitraire donnerait à quiconque détient le jeton le droit de faire lire n'importe
/// quel fichier de la machine du démon, de le ranger dans le store, puis de le relire par
/// `search.query`. Ce serait une lecture de fichiers arbitraires déguisée en fonctionnalité
/// d'import — et aucune validation de chemin ne rattrape ça de façon convaincante, parce que
/// le démon n'a aucun moyen de savoir ce que l'opérateur considère comme légitime.
///
/// L'opérateur le sait, lui. Il le déclare au démarrage, et un client ne peut que choisir
/// dans cette liste. Fail closed : sans `--profile`, aucun import n'est possible, et le
/// message d'erreur dit quoi faire.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    paths: Vec<Utf8PathBuf>,
}

impl Sources {
    /// Les profils déclarés par l'opérateur.
    #[must_use]
    pub fn new(paths: Vec<Utf8PathBuf>) -> Self {
        Self { paths }
    }

    /// Les chemins, dans l'ordre où un client les désigne.
    #[must_use]
    pub fn paths(&self) -> &[Utf8PathBuf] {
        &self.paths
    }

    /// Le profil de rang `index`.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&Utf8Path> {
        self.paths.get(index).map(Utf8PathBuf::as_path)
    }

    /// Vrai si aucun profil n'est déclaré.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }
}

/// Ce qu'un job en cours laisse observer.
#[derive(Debug)]
struct Entry {
    snapshot: Snapshot,
    /// La poignée partagée avec le fil de travail. Absente pour un job terminé.
    progress: Option<Arc<Progress>>,
    /// Le brouillon d'un [`Kind::FilterCount`], pris au démarrage. Jamais dans l'instantané.
    draft: Option<Draft>,
}

impl Entry {
    /// Une entrée neuve, en file.
    fn queued(id: u64, kind: Kind, draft: Option<Draft>) -> Self {
        Self {
            snapshot: Snapshot {
                id,
                kind,
                state: State::Queued,
                done: 0,
                total: 0,
                message: None,
                queued_at: now(),
                finished_at: None,
                filter: None,
                accounts: Vec::new(),
            },
            progress: None,
            draft,
        }
    }

    /// L'instantané, avec les compteurs relus dans la poignée vivante.
    fn read(&self) -> Snapshot {
        let mut snapshot = self.snapshot.clone();
        if let Some(progress) = &self.progress {
            snapshot.done = progress.done();
            snapshot.total = progress.total();
        }
        snapshot
    }
}

/// Combien de jobs sont en file ou en cours — et qui prévenir quand l'un d'eux finit.
///
/// ## Pourquoi la passe de fond des vecteurs en a besoin
///
/// Une passe de vectorisation tient 343 Mio de modèle ; une moisson peut en demander 170. Les
/// deux à la fois approchent le plafond de 500 Mo du démon (critère 2 de la phase 2). La passe de
/// fond ne démarre donc que quand aucun job n'est actif, et s'arrête dès qu'un job arrive : la
/// crête est celle du plus gros des deux, pas leur somme.
///
/// Compté **à la mise en file** et décompté **à la sortie du fil de travail**, par un gardien :
/// chaque chemin de sortie de `run_one` — y compris le job annulé avant de démarrer — décompte.
#[derive(Clone, Default)]
pub struct Activity {
    inner: Arc<ActivityInner>,
}

#[derive(Default)]
struct ActivityInner {
    active: AtomicU64,
    /// La part de `active` tenue par [`Activity::hold`] — aujourd'hui l'enfant de la recherche par
    /// le sens. La passe de fond ne la traite pas comme un job : elle peut confier son travail à
    /// cet enfant, qui a déjà le modèle — voir `crate::vectors`.
    held: AtomicU64,
    listener: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for Activity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Activity")
            .field("active", &self.active())
            .finish_non_exhaustive()
    }
}

impl Activity {
    /// Combien de jobs sont en file ou en cours.
    #[must_use]
    pub fn active(&self) -> u64 {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Qui prévenir à la fin de chaque job, quel qu'en soit l'issue.
    pub fn listen(&self, listener: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut slot) = self.inner.listener.lock() {
            *slot = Some(Box::new(listener));
        }
    }

    /// Combien de **jobs** sont en file ou en cours, sans les travaux tenus par [`Self::hold`].
    #[must_use]
    pub fn jobs(&self) -> u64 {
        self.active().saturating_sub(self.held())
    }

    /// Combien de travaux sont tenus par [`Self::hold`].
    #[must_use]
    pub fn held(&self) -> u64 {
        self.inner.held.load(Ordering::SeqCst)
    }

    /// Prévient l'abonné sans rien compter : un travail tenu vient de changer d'état — l'enfant de
    /// la recherche est prêt, et la passe de fond peut lui confier ce qui attendait.
    pub fn notify(&self) {
        if let Ok(slot) = self.inner.listener.lock()
            && let Some(listener) = slot.as_ref()
        {
            listener();
        }
    }

    /// Compte un travail lourd fait **hors** des jobs, le temps que vit le gardien rendu : la
    /// passe de fond des vecteurs attend qu'il finisse, comme pour un job.
    #[must_use]
    pub fn hold(&self) -> Held {
        self.inner.held.fetch_add(1, Ordering::SeqCst);
        self.begin();
        Held(self.clone())
    }

    pub(crate) fn begin(&self) {
        self.inner.active.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn end(&self) {
        // Jamais sous zéro : un décompte de trop serait un défaut, pas une raison de paniquer.
        let _ = self
            .inner
            .active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if let Ok(slot) = self.inner.listener.lock()
            && let Some(listener) = slot.as_ref()
        {
            listener();
        }
    }
}

/// Un travail compté par [`Activity::hold`], décompté à sa destruction.
#[derive(Debug)]
pub struct Held(Activity);

impl Drop for Held {
    fn drop(&mut self) {
        // Le compte des tenus d'abord : quand l'abonné est prévenu par `end`, il doit voir un
        // enfant qui n'est plus là.
        let _ = self
            .0
            .inner
            .held
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        self.0.end();
    }
}

/// Décompte un job à sa destruction, sur tous les chemins.
struct Ended<'a>(&'a Activity);

impl Drop for Ended<'_> {
    fn drop(&mut self) {
        self.0.end();
    }
}

/// Le registre et la file des jobs.
#[derive(Clone)]
pub struct Jobs {
    inner: Arc<Mutex<Vec<Entry>>>,
    next_id: Arc<AtomicU64>,
    queue: mpsc::Sender<u64>,
    sources: Arc<Sources>,
    activity: Activity,
    /// Vrai dès que l'arrêt est demandé. Lu et écrit **sous le verrou du registre** : un job mis
    /// en file à côté de [`Jobs::close`] est soit annulé par elle, soit refusé — jamais oublié.
    closed: Arc<AtomicBool>,
}

impl std::fmt::Debug for Jobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Jobs").finish_non_exhaustive()
    }
}

/// Ce qui peut empêcher un job de démarrer.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// L'opérateur n'a déclaré aucun profil importable.
    #[error("aucun profil importable n'est déclaré : démarrer maild avec --profile")]
    NoSources,
    /// Le rang demandé ne correspond à aucun profil déclaré.
    #[error("profil inconnu : {0} déclarés")]
    UnknownSource(usize),
    /// Le fil de travail est mort. Ne devrait pas arriver ; le dire plutôt que l'ignorer.
    #[error("le fil de travail des jobs est arrêté")]
    WorkerGone,
    /// Le démon s'arrête : ce job serait coupé en route.
    #[error("le démon s'arrête")]
    Stopping,
}

impl Jobs {
    /// Monte le registre et démarre le fil de travail.
    ///
    /// `mailbox` est la boîte que servent l'API et MCP : le fil s'en sert uniquement pour
    /// remonter l'index après une réindexation, jamais pour écrire.
    #[must_use]
    pub fn start(mailbox: Arc<Mutex<Mailbox>>, store: Utf8PathBuf, sources: Sources) -> Self {
        Self::start_with(mailbox, store, sources, Activity::default())
    }

    /// [`Self::start`], avec le compteur d'activité que la passe de fond des vecteurs lit.
    #[must_use]
    pub fn start_with(
        mailbox: Arc<Mutex<Mailbox>>,
        store: Utf8PathBuf,
        sources: Sources,
        activity: Activity,
    ) -> Self {
        Self::start_over(mailbox, store, sources, activity, Box::new(sync), RETRY)
    }

    /// [`Self::start_with`], avec ce qui synchronise et les délais des reprises.
    ///
    /// [`sync`] exige TLS et un secret du trousseau : sans cette couture, la reprise d'une
    /// synchronisation ratée n'aurait aucun test.
    fn start_over(
        mailbox: Arc<Mutex<Mailbox>>,
        store: Utf8PathBuf,
        sources: Sources,
        activity: Activity,
        harvest: Box<Harvest>,
        pace: [Duration; 3],
    ) -> Self {
        let (queue, receiver) = mpsc::channel::<u64>();
        let inner = Arc::new(Mutex::new(Vec::<Entry>::new()));
        let jobs = Self {
            inner: Arc::clone(&inner),
            next_id: Arc::new(AtomicU64::new(1)),
            queue,
            sources: Arc::new(sources),
            activity: activity.clone(),
            closed: Arc::new(AtomicBool::new(false)),
        };

        // Le fil vit aussi longtemps que le démon. Il se termine quand le dernier `Sender`
        // est détruit, c'est-à-dire à l'arrêt du processus.
        let worker = Worker {
            registry: inner,
            mailbox,
            store,
            sources: Arc::clone(&jobs.sources),
            activity,
            next_id: Arc::clone(&jobs.next_id),
            closed: Arc::clone(&jobs.closed),
            harvest,
            retries: RefCell::new(Retries::new(pace)),
        };
        std::thread::Builder::new()
            .name("mailcore-jobs".to_owned())
            .spawn(move || worker.run(&receiver))
            // Ne pas pouvoir créer un fil est une panne du système, pas une condition qu'on
            // sait rattraper. Le démon sert quand même en lecture ; les jobs resteront en
            // file, et `jobs.list` le montrera.
            .map_or_else(
                |source| tracing::error!(%source, "fil de travail des jobs non démarré"),
                |_| tracing::debug!("fil de travail des jobs démarré"),
            );

        jobs
    }

    /// Les profils importables déclarés par l'opérateur.
    #[must_use]
    pub fn sources(&self) -> &Sources {
        &self.sources
    }

    /// Met un job en file et rend son identifiant.
    ///
    /// # Errors
    ///
    /// [`StartError`] si le profil demandé n'existe pas ou si le fil de travail est mort.
    pub fn enqueue(&self, kind: Kind) -> Result<u64, StartError> {
        self.push(kind, None)
    }

    /// Met en file le comptage d'un filtre pas encore écrit ([`Kind::FilterCount`]).
    ///
    /// # Errors
    ///
    /// Comme [`Self::enqueue`].
    pub fn enqueue_count(&self, draft: Draft) -> Result<u64, StartError> {
        self.push(Kind::FilterCount, Some(draft))
    }

    fn push(&self, kind: Kind, draft: Option<Draft>) -> Result<u64, StartError> {
        if let Kind::Import { source, .. } = kind {
            if self.sources.is_empty() {
                return Err(StartError::NoSources);
            }
            if self.sources.get(source).is_none() {
                return Err(StartError::UnknownSource(self.sources.paths().len()));
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let entry = Entry::queued(id, kind, draft);

        {
            let mut registry = self.lock();
            if self.closed.load(Ordering::Relaxed) {
                return Err(StartError::Stopping);
            }
            registry.push(entry);
            prune(&mut registry);
        }

        // Compté **avant** l'envoi : le fil de travail peut le décompter aussitôt reçu.
        self.activity.begin();
        if self.queue.send(id).is_err() {
            self.activity.end();
            // **L'entrée repart avec l'envoi raté.** Laissée « en file », elle ne s'exécuterait
            // jamais, et `watch::covered` y verrait la synchronisation à venir : chaque arrivée
            // annoncée était avalée, sans un mot.
            self.lock().retain(|entry| entry.snapshot.id != id);
            return Err(StartError::WorkerGone);
        }
        tracing::info!(id, kind = kind.as_str(), "job mis en file");
        Ok(id)
    }

    /// Met en file une mise à jour de l'index après une lecture de PDF ([`Kind::Follow`]), et rend
    /// son identifiant — ou `None` si un job **en file** la fera de toute façon.
    ///
    /// **En file, et pas en cours** : un job en cours a peut-être déjà passé sa mise à jour de
    /// l'index, et les messages remis après seraient oubliés jusqu'à la suivante — la leçon de
    /// `watch::covered`. **Et seulement une réindexation ou une autre mise à jour**, jamais une
    /// moisson : une moisson dont tous les comptes échouent rend la main avant sa mise à jour de
    /// l'index (relu le 2026-10-20). Une mise à jour de trop ne coûte qu'un compte sur un index
    /// partiel. Et le registre ne garde que la dernière mise à jour finie : une par
    /// passage d'un rattrapage pousserait hors de l'historique le bilan d'un import.
    pub fn follow(&self) -> Option<u64> {
        {
            let mut registry = self.lock();
            let covered = registry.iter().any(|entry| {
                entry.snapshot.state == State::Queued
                    && matches!(entry.snapshot.kind, Kind::Index | Kind::Follow)
            });
            if covered {
                return None;
            }
            let last = registry.iter().rposition(|entry| {
                entry.snapshot.kind == Kind::Follow && entry.snapshot.state.is_final()
            });
            let mut index = 0;
            registry.retain(|entry| {
                let keep = !(entry.snapshot.kind == Kind::Follow
                    && entry.snapshot.state.is_final()
                    && Some(index) != last);
                index += 1;
                keep
            });
        }
        self.enqueue(Kind::Follow).ok()
    }

    /// Tous les jobs connus, du plus récent au plus ancien.
    #[must_use]
    pub fn list(&self) -> Vec<Snapshot> {
        let registry = self.lock();
        registry.iter().rev().map(Entry::read).collect()
    }

    /// Un job par son identifiant.
    #[must_use]
    pub fn get(&self, id: u64) -> Option<Snapshot> {
        let registry = self.lock();
        registry
            .iter()
            .find(|entry| entry.snapshot.id == id)
            .map(Entry::read)
    }

    /// Demande l'arrêt d'un job.
    ///
    /// Rend l'instantané mis à jour, ou `None` si l'identifiant est inconnu. Un job déjà
    /// terminé est rendu tel quel : annuler ce qui est fini n'est pas une erreur, c'est une
    /// course perdue par le client, et lui rendre une erreur l'obligerait à la traiter.
    ///
    /// L'arrêt est **coopératif** : le job s'arrête à sa prochaine vérification. Un job en
    /// file, lui, passe directement à `cancelled` sans jamais démarrer.
    pub fn cancel(&self, id: u64) -> Option<Snapshot> {
        let mut registry = self.lock();
        let entry = registry.iter_mut().find(|entry| entry.snapshot.id == id)?;

        match entry.snapshot.state {
            State::Running => {
                if let Some(progress) = &entry.progress {
                    progress.cancel();
                }
                tracing::info!(id, "annulation demandée");
            }
            State::Queued => {
                entry.snapshot.state = State::Cancelled;
                entry.snapshot.finished_at = Some(now());
                entry.snapshot.message = Some("annulé avant démarrage".to_owned());
                tracing::info!(id, "job annulé avant démarrage");
            }
            State::Done | State::Cancelled | State::Failed => {}
        }
        Some(entry.read())
    }

    /// Ferme la file : plus aucun job n'entre, ceux qui attendent sont annulés, et celui qui
    /// tourne est prié de s'arrêter. N'attend rien — voir [`Jobs::settle`].
    pub fn close(&self) {
        let pending: Vec<u64> = {
            let registry = self.lock();
            self.closed.store(true, Ordering::Relaxed);
            registry
                .iter()
                .filter(|entry| !entry.snapshot.state.is_final())
                .map(|entry| entry.snapshot.id)
                .collect()
        };
        for id in pending {
            self.cancel(id);
        }
    }

    /// Attend que plus aucun job ne tourne, au plus `patience`. Rend faux s'il en reste un.
    ///
    /// **Bornée, contrairement à l'attente du facteur** : un job coupé ne perd rien. Ses écritures
    /// sont des transactions, et la moisson suivante reprend où il en était. Un serveur IMAP muet,
    /// lui, retiendrait l'arrêt deux minutes.
    #[must_use]
    pub fn settle(&self, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        loop {
            let running = self
                .lock()
                .iter()
                .any(|entry| entry.snapshot.state == State::Running);
            if !running {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Le registre. Un verrou empoisonné vient d'une panique ailleurs ; l'état du registre
    /// reste cohérent, et refuser tout le reste de la session serait pire.
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ce que l'utilisateur lit sur un job qui a paniqué.
const PANICKED: &str = "la tâche s'est arrêtée sur une erreur interne et n'est pas relancée : le \
                        journal dit pourquoi";

/// Une passe de suivi d'une moisson, isolée des autres : `Err(())` si elle a échoué ou paniqué, la
/// raison étant alors au journal.
///
/// Sans cette isolation, une passe qui panique à chaque fois — les filtres, sur un message que
/// l'analyseur ne supporte pas — ferait échouer le job avant l'indexation, donc rendrait
/// introuvable tout le courrier suivant.
fn shielded<T>(passe: &'static str, work: impl FnOnce() -> mailcore::Result<T>) -> Result<T, ()> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(source)) => {
            tracing::warn!(passe, %source, "passe non faite après la moisson");
            Err(())
        }
        Err(_) => {
            tracing::error!(
                passe,
                "panique d'une passe après la moisson : les autres continuent"
            );
            Err(())
        }
    }
}

/// Le fil de travail : un job à la fois, dans l'ordre de la file.
struct Worker {
    registry: Arc<Mutex<Vec<Entry>>>,
    mailbox: Arc<Mutex<Mailbox>>,
    store: Utf8PathBuf,
    sources: Arc<Sources>,
    activity: Activity,
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    /// Ce qui synchronise : [`sync`], ou un essai.
    harvest: Box<Harvest>,
    retries: RefCell<Retries>,
}

/// Ce qui synchronise un compte, ou tous.
type Harvest = dyn Fn(&Store, Option<i64>, &Progress) -> Synced + Send;

/// Les délais des reprises d'une synchronisation ratée : une minute, deux, cinq, puis plus rien
/// avant une réussite.
///
/// Bornées parce qu'insister fait bloquer un compte ; et le veilleur, l'échéance et l'utilisateur
/// demandent encore des synchronisations de leur côté.
const RETRY: [Duration; 3] = [
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// Le bilan d'une synchronisation : la phrase, et ce qui mérite une reprise.
struct Synced {
    said: Result<String, String>,
    /// Vrai si des comptes ont répondu sans qu'un seul dossier à lire n'ait pu l'être.
    barren: bool,
    /// Ce qui a raté pour une raison qui passe.
    again: Vec<(Option<i64>, Missed)>,
    /// Ce qui a marché : les reprises repartent de zéro.
    sound: Vec<(Option<i64>, Missed)>,
    /// Pourquoi chaque compte a marché ou non, pour l'écran.
    accounts: Vec<AccountFate>,
}

/// Ce qui a manqué. Compté à part : un dossier que son serveur refuse pour toujours épuise ses
/// reprises, et ne doit pas en priver le compte le jour où le réseau tombe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Missed {
    /// Le compte entier.
    Account,
    /// Un ou plusieurs de ses dossiers.
    Folders,
}

/// Les reprises en attente, par compte (`None` : tous, quand on n'a pas pu savoir lesquels).
struct Retries {
    pace: [Duration; 3],
    /// Combien de reprises ont été demandées depuis la dernière réussite, et quand part la suivante.
    missed: HashMap<(Option<i64>, Missed), (usize, Option<Instant>)>,
}

impl Retries {
    fn new(pace: [Duration; 3]) -> Self {
        Self {
            pace,
            missed: HashMap::new(),
        }
    }

    /// Prend acte d'une synchronisation.
    ///
    /// Une reprise déjà prévue **garde son heure** : sans ça, une boîte où les annonces se suivent
    /// repousserait la sienne indéfiniment, ou les userait toutes en une minute.
    fn note(&mut self, synced: &Synced, now: Instant) {
        for key in &synced.sound {
            self.missed.remove(key);
        }
        for key in &synced.again {
            let (tried, due) = self.missed.entry(*key).or_default();
            if due.is_some() {
                continue;
            }
            match self.pace.get(*tried) {
                Some(wait) => {
                    *tried += 1;
                    *due = Some(now + *wait);
                    tracing::info!(
                        compte = key.0,
                        attente = wait.as_secs(),
                        "synchronisation ratée : reprise prévue"
                    );
                }
                None => tracing::warn!(
                    compte = key.0,
                    "synchronisation encore ratée : plus de reprise avant une réussite"
                ),
            }
        }
    }

    /// Quand part la prochaine.
    fn next(&self) -> Option<Instant> {
        self.missed.values().filter_map(|(_, due)| *due).min()
    }

    /// Retire et rend les comptes dont l'heure est venue.
    fn take_due(&mut self, now: Instant) -> Vec<Option<i64>> {
        let mut out = Vec::new();
        for ((account, _), (_, due)) in &mut self.missed {
            if due.is_some_and(|at| at <= now) {
                *due = None;
                if !out.contains(account) {
                    out.push(*account);
                }
            }
        }
        out
    }
}

impl Worker {
    /// Boucle jusqu'à ce que le dernier émetteur disparaisse.
    fn run(self, queue: &mpsc::Receiver<u64>) {
        loop {
            // L'emprunt est rendu avant l'attente : les reprises se notent pendant un job.
            let next = self.retries.borrow().next();
            let received = match next {
                None => queue
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                Some(at) => queue.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match received {
                Ok(id) => self.run_one(id),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let due = self.retries.borrow_mut().take_due(Instant::now());
            for account in due {
                self.sync_again(account);
            }
        }
        tracing::debug!("fil de travail des jobs terminé");
    }

    /// Refait une synchronisation ratée. Un job ordinaire : il se voit, et s'annule.
    fn sync_again(&self, account: Option<i64>) {
        let id = {
            let mut registry = self.lock();
            // Une synchronisation **en file** la fera ; celle-là notera son propre échec.
            let covered = registry.iter().any(|entry| {
                entry.snapshot.state == State::Queued
                    && matches!(entry.snapshot.kind, Kind::Sync { account: wanted }
                        if wanted.is_none() || wanted == account)
            });
            if covered || self.closed.load(Ordering::Relaxed) {
                return;
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            registry.push(Entry::queued(id, Kind::Sync { account }, None));
            prune(&mut registry);
            id
        };
        self.activity.begin();
        self.run_one(id);
    }

    /// Synchronise, et prend acte de ce qui doit être repris.
    fn harvest(&self, store: &Store, account: Option<i64>, progress: &Progress) -> Synced {
        let synced = (self.harvest)(store, account, progress);
        if !progress.is_cancelled() {
            self.retries.borrow_mut().note(&synced, Instant::now());
        }
        synced
    }

    /// Exécute un job et met le registre à jour.
    fn run_one(&self, id: u64) {
        // Décompté à la sortie, quelle qu'elle soit — y compris le job annulé en file.
        let _ended = Ended(&self.activity);
        let progress = Arc::new(Progress::new());

        // Passage en `running`, sauf si le client a annulé pendant l'attente en file.
        let (kind, draft) = {
            let mut registry = self.lock();
            let Some(entry) = registry.iter_mut().find(|entry| entry.snapshot.id == id) else {
                return;
            };
            if entry.snapshot.state != State::Queued {
                return;
            }
            entry.snapshot.state = State::Running;
            entry.progress = Some(Arc::clone(&progress));
            (entry.snapshot.kind, entry.draft.take())
        };

        tracing::info!(id, kind = kind.as_str(), "job démarré");
        let mut filter = None;
        let mut accounts = Vec::new();
        // **Une panique coûte ce job, pas le fil.** Elle l'emportait : le job restait « en cours »,
        // et plus aucune synchronisation, poussée ni indexation ne tournait jusqu'au redémarrage —
        // où la même entrée le tuait de nouveau. Le job est rendu `failed` et **n'est pas rejoué** :
        // ce qu'il avait commencé chez un serveur est écrit dans le store, et c'est la prochaine
        // synchronisation demandée qui le tranchera, en interrogeant (`mailsync::moves`, `sent`).
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            self.execute(kind, draft, &progress, &mut filter, &mut accounts)
        }))
        .unwrap_or_else(|_| {
            // Ni la charge de la panique ni le sujet du message : `maild::panics` dit l'endroit.
            tracing::error!(id, kind = kind.as_str(), "panique d'un job");
            Err(PANICKED.to_owned())
        });

        let (state, message) = match outcome {
            Ok(summary) if progress.is_cancelled() => (State::Cancelled, Some(summary)),
            Ok(summary) => (State::Done, Some(summary)),
            Err(summary) => (State::Failed, Some(summary)),
        };

        {
            let mut registry = self.lock();
            if let Some(entry) = registry.iter_mut().find(|entry| entry.snapshot.id == id) {
                // Les compteurs sont figés dans l'instantané avant de lâcher la poignée :
                // après, plus personne ne la lit et la progression serait perdue.
                entry.snapshot.done = progress.done();
                entry.snapshot.total = progress.total();
                entry.snapshot.state = state;
                entry.snapshot.message = message;
                entry.snapshot.finished_at = Some(now());
                entry.snapshot.filter = filter;
                entry.snapshot.accounts = accounts;
                entry.progress = None;
            }
        }
        tracing::info!(id, state = state.as_str(), "job terminé");
    }

    /// Fait le travail. Rend un bilan lisible, ou une raison d'échec.
    ///
    /// Les deux traversent le réseau : ni chemin de fichier, ni fragment de message. La
    /// cause réelle est journalisée ici, côté démon.
    fn execute(
        &self,
        kind: Kind,
        draft: Option<Draft>,
        progress: &Progress,
        filter: &mut Option<mailapi::dto::FilterApplied>,
        accounts: &mut Vec<AccountFate>,
    ) -> Result<String, String> {
        #[cfg(test)]
        assert!(
            !matches!(
                kind,
                Kind::FilterApply {
                    filter: tests::PANICS,
                    ..
                }
            ),
            "panique voulue par le test, avec un contenu-de-message"
        );
        let store = Store::open(&self.store).map_err(|source| {
            tracing::error!(%source, "ouverture du store pour un job");
            if source.is_newer_schema() {
                return crate::UPDATED.to_owned();
            }
            if let Kind::Sync { account } = kind
                && source.is_locked()
            {
                self.retries
                    .borrow_mut()
                    .note(&Synced::store_locked(account), Instant::now());
            }
            "le store est inutilisable".to_owned()
        })?;

        match kind {
            Kind::FilterApply {
                filter: id,
                dry_run,
            } => {
                let (said, applied) = apply_filter(&store, id, dry_run, progress, |account| {
                    self.harvest(&store, Some(account), progress).said
                })?;
                *filter = Some(applied);
                Ok(said)
            }
            Kind::FilterCount => {
                let Some(Draft(spec)) = draft else {
                    return Err("le brouillon du filtre a disparu de la file".to_owned());
                };
                let (said, counted) = count_draft(&store, &spec, progress)?;
                *filter = Some(counted);
                Ok(said)
            }
            Kind::Import {
                source,
                dry_run,
                include_feeds,
                include_orphans,
            } => {
                let Some(profile) = self.sources.get(source) else {
                    return Err("profil inconnu".to_owned());
                };
                let mut options = ImportOptions::new(profile.as_std_path());
                options.dry_run = dry_run;
                options.include_feeds = include_feeds;
                options.include_orphans = include_orphans;

                let stats = import_profile(&store, &options, progress).map_err(|source| {
                    tracing::error!(%source, "import en échec");
                    "l'import a échoué : le journal dit pourquoi".to_owned()
                })?;
                Ok(imported(&stats))
            }

            Kind::Index => {
                let stats = mailcore::index::rebuild(&store, progress).map_err(|source| {
                    tracing::error!(%source, "indexation en échec");
                    "l'indexation a échoué : le journal dit pourquoi".to_owned()
                })?;

                // **Le point de tout ça.** Sans ce rechargement, le démon annoncerait
                // « indexation terminée » puis continuerait de chercher dans l'ancien index
                // jusqu'à son redémarrage.
                let available = self.reload_search();
                Ok(format!(
                    "{} messages indexés{}, recherche {}",
                    stats.indexed,
                    unreadable(stats.unreadable),
                    if available {
                        "disponible"
                    } else {
                        "indisponible"
                    }
                ))
            }

            // Construit hors de la file, à côté de l'ancien : ici, seulement la fin.
            Kind::Upgrade => {
                let ready = mailcore::index::upgrade::finish(&store, progress).map_err(|source| {
                    tracing::error!(%source, "index tolérant non mis en service");
                    "l'index n'a pas pu être amélioré, l'ancien reste en service : le journal dit \
                     pourquoi"
                        .to_owned()
                })?;
                if ready {
                    self.reload_search();
                }
                Ok(if ready {
                    "la recherche tolère les accents et les pluriels"
                } else {
                    "du courrier est arrivé entre-temps : l'index sera fini plus tard"
                }
                .to_owned())
            }

            Kind::Thread => {
                let stats = mailcore::thread::rebuild(&store, progress).map_err(|source| {
                    tracing::error!(%source, "threading en échec");
                    "les échanges n'ont pas pu être regroupés : le journal dit pourquoi".to_owned()
                })?;
                Ok(format!("{} échanges regroupés", stats.threads))
            }

            // **Une reconstruction complète, demandée explicitement.** La moisson, elle, avance le
            // carnet sans tout refaire ; ce job reste le moyen de repartir de zéro quand on
            // soupçonne une dérive — un message dont les références ont disparu garde sa
            // contribution, et seule la reconstruction la retire.
            Kind::Contacts => {
                let stats = mailcore::contacts::rebuild(&store, progress).map_err(|source| {
                    tracing::error!(%source, "carnet en échec");
                    "le carnet d'adresses n'a pas pu être refait : le journal dit pourquoi"
                        .to_owned()
                })?;
                // Les envois sont dits, parce que c'est le contrôle du carnet : un zéro veut
                // dire que le classement n'a plus qu'un signal sur deux.
                Ok(format!(
                    "{} adresses, {} messages envoyés reconnus sur {} parcourus",
                    stats.addresses, stats.outgoing, stats.scanned
                ))
            }

            // Le texte des PDF que la passe de fond vient de lire : l'index seul, les vecteurs
            // suivent d'eux-mêmes.
            Kind::Follow => {
                let stats = mailcore::index::update(&store, progress).map_err(|source| {
                    tracing::error!(%source, "index non mis à jour après la lecture des PDF");
                    "le texte des PDF joints n'est pas entré dans la recherche : le journal dit pourquoi"
                        .to_owned()
                })?;
                if stats.indexed > 0 {
                    self.reload_search();
                }
                Ok(format!(
                    "le texte des PDF de {} entre dans la recherche",
                    counted(stats.indexed, "message", "messages")
                ))
            }

            Kind::Sync { account } => {
                let synced = self.harvest(&store, account, progress);
                // Avant l'échec : c'est lui qu'ils expliquent.
                accounts.clone_from(&synced.accounts);
                let said = synced.said?;
                // **Le carnet suit la moisson**, depuis le 2026-09-11. Avant, une personne à qui
                // on venait d'écrire n'apparaissait en complétion qu'après un
                // `mail contacts rebuild` lancé à la main — autant dire jamais.
                //
                // C'est possible parce que la passe est **incrémentale** : elle ne regarde que
                // ce qu'elle n'a pas encore compté. Une reconstruction complète ici serait
                // intenable, `IDLE` mettant un `Kind::Sync` en file à chaque arrivée de
                // courrier — des minutes de processeur par mail reçu.
                //
                // Elle est faite ici plutôt que dans un job enchaîné : elle ne coûte rien quand
                // rien n'est arrivé, et un second job ferait clignoter le panneau des tâches à
                // chaque message.
                let mut said = said;

                // **Les filtres, depuis le 2026-12-10** (`docs/design-filtres.md`). Juste après la
                // moisson : ce qui vient d'arriver dans une boîte de réception est examiné, et
                // ce qu'une règle range est mis en file. Puis, pour chaque compte où quelque
                // chose a été mis en file, **un second passage** de synchronisation : la poussée
                // est le pré-passage d'une synchronisation, et sans lui le message attendrait la
                // prochaine arrivée. Il ne boucle pas — au second passage, tout est examiné.
                //
                // Comme les trois passes qui suivent, un échec ici ne fait pas échouer la
                // moisson : le courrier est arrivé.
                match shielded("filtres", || {
                    mailcore::filters::update(&store, account.map(mailcore::AccountId), now())
                }) {
                    Ok(stats) => {
                        if stats.staged > 0 {
                            said.push_str(&format!(
                                " — {} par les filtres",
                                counted(stats.staged, "message rangé", "messages rangés")
                            ));
                        }
                        for pushed in stats.accounts {
                            if progress.is_cancelled() {
                                break;
                            }
                            if let Err(reason) = self.harvest(&store, Some(pushed.0), progress).said
                            {
                                tracing::warn!(compte = pushed.0, "rangement non poussé");
                                said.push_str(&format!(
                                    " — rangement en attente de la prochaine synchronisation \
                                     ({reason})"
                                ));
                            }
                        }
                    }
                    Err(()) => {
                        said.push_str(" — filtres non appliqués, le journal dit pourquoi");
                    }
                }

                // **L'index suit aussi**, et pour la même raison : sans lui, le courrier
                // arrivait et la recherche l'ignorait jusqu'à une réindexation à la main.
                // L'index d'abord, parce que c'est lui qu'on interroge en premier après une
                // moisson.
                match shielded("index", || mailcore::index::update(&store, progress)) {
                    Ok(stats) if stats.indexed > 0 => {
                        // Sans ce rechargement, le démon continuerait de chercher dans
                        // l'ancien index jusqu'à son redémarrage. Le même point que `Kind::Index`.
                        self.reload_search();
                        tracing::info!(
                            messages = stats.indexed,
                            illisibles = stats.unreadable,
                            "index mis à jour"
                        );
                        if stats.unreadable > 0 {
                            said.push_str(&format!(
                                " — {}",
                                counted(
                                    stats.unreadable,
                                    "contenu illisible, trouvable par son seul en-tête",
                                    "contenus illisibles, trouvables par leurs seuls en-têtes"
                                )
                            ));
                        }
                    }
                    Ok(_) => {}
                    // Aucune des trois passes de suivi ne fait échouer la moisson : le courrier
                    // est arrivé, et c'est ce que l'utilisateur attendait. Le dire, et continuer.
                    Err(()) => {
                        said.push_str(" — recherche non mise à jour, le journal dit pourquoi");
                    }
                }

                // **Les fils suivent, depuis le 2026-09-13.** C'était le dernier des trois
                // dérivés à ne pas suivre la moisson : une réponse arrivait et se présentait
                // comme un message isolé jusqu'à un `mail thread` lancé à la main.
                //
                // Elle est plus qu'un rattrapage des nouveaux — un fil se calcule à partir de
                // messages qui arrivent **après** celui qu'on traite — donc elle recalcule le
                // voisinage touché. Voir `mailcore::thread::update`. Quand ce voisinage est trop
                // large, elle refait tout et le dit : c'est ce que `full_pass` porte, et le journal
                // le garde parce qu'une passe qui a coûté une minute ne doit pas passer pour une
                // passe qui a coûté un millième de seconde.
                match shielded("fils", || mailcore::thread::update(&store, progress)) {
                    Ok(stats) if stats.messages > 0 => {
                        tracing::info!(
                            messages = stats.messages,
                            complete = stats.full_pass,
                            "échanges mis à jour"
                        );
                    }
                    Ok(_) => {}
                    Err(()) => {
                        said.push_str(" — échanges non mis à jour, le journal dit pourquoi");
                    }
                }

                match shielded("carnet", || mailcore::contacts::update(&store, progress)) {
                    Ok(stats) if stats.scanned > 0 => {
                        tracing::info!(adresses = stats.addresses, "carnet mis à jour");
                    }
                    Ok(_) => {}
                    Err(()) => {
                        said.push_str(
                            " — carnet d'adresses non mis à jour, le journal dit pourquoi",
                        );
                    }
                }
                // Décidé **après** les passes : ce qu'une moisson précédente a laissé se range et
                // s'indexe quand même.
                if synced.barren && !progress.is_cancelled() {
                    return Err(format!("rien n'a pu être relevé : {said}"));
                }
                Ok(said)
            }
        }
    }

    /// Remonte l'index de la boîte servie aux clients.
    fn reload_search(&self) -> bool {
        let mut mailbox = self
            .mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mailbox.reload_search()
    }

    /// Le registre, verrou empoisonné toléré — même raison que dans [`Jobs::lock`].
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Ce qu'une passe d'index dit des messages dont le contenu ne se lit pas. Rien s'il n'y en a pas.
fn unreadable(count: u64) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(", dont {count} au contenu illisible, trouvables par leurs seuls en-têtes")
    }
}

/// Évince les jobs terminés les plus anciens au-delà de [`HISTORY`].
///
/// Ne touche jamais à un job en file ou en cours : leur oubli ferait disparaître un travail
/// qui tourne encore, et le client qui l'observe croirait à une panne.
fn prune(registry: &mut Vec<Entry>) {
    let finished = registry
        .iter()
        .filter(|entry| entry.snapshot.state.is_final())
        .count();
    if finished <= HISTORY {
        return;
    }

    let mut to_drop = finished - HISTORY;
    registry.retain(|entry| {
        if to_drop > 0 && entry.snapshot.state.is_final() {
            to_drop -= 1;
            return false;
        }
        true
    });
}

/// Le corps du job [`Kind::FilterCount`] : combien de messages le brouillon prendrait.
fn count_draft(
    store: &Store,
    spec: &mailcore::store::filters::FilterSpec,
    progress: &Progress,
) -> Result<(String, mailapi::dto::FilterApplied), String> {
    let counted =
        mailcore::filters::count_draft(store, spec, now(), progress).map_err(filter_refusal)?;
    let numbers = mailapi::dto::FilterApplied {
        matched: counted.matched,
        staged: counted.staged,
        refused: u64::try_from(counted.refused.len()).unwrap_or(u64::MAX),
        last_refusal: counted.refused.last().map(|it| it.1.clone()),
    };
    if progress.is_cancelled() {
        return Ok(("comptage annulé".to_owned(), numbers));
    }
    Ok((format!("{}, sans rien ranger", matching(&numbers)), numbers))
}

fn accounts_down(n: usize) -> String {
    counted(n, "compte en échec", "comptes en échec")
}

fn folders_down(n: usize) -> String {
    counted(n, "dossier en échec", "dossiers en échec")
}

/// Un nombre et son nom, accordé.
fn counted(n: impl std::fmt::Display + PartialEq + From<u8>, one: &str, many: &str) -> String {
    let name = if n == 1_u8.into() { one } else { many };
    format!("{n} {name}")
}

/// Ce qu'un comptage a trouvé.
fn matching(numbers: &mailapi::dto::FilterApplied) -> String {
    let matched = "correspond à ce filtre, dans la boîte de réception";
    let many = "correspondent à ce filtre, dans la boîte de réception";
    counted(
        numbers.matched,
        &format!("message {matched}"),
        &format!("messages {many}"),
    )
}

/// Un refus du store est une phrase pour l'utilisateur, rendue telle quelle ; tout autre échec
/// est journalisé ici et rendu sans détail.
fn filter_refusal(source: mailcore::Error) -> String {
    match source {
        mailcore::Error::FilterRefused { reason } | mailcore::Error::MoveRefused { reason } => {
            reason
        }
        other => {
            tracing::error!(source = %other, "filtre en échec");
            "le filtre n'a pas pu être appliqué : le journal dit pourquoi".to_owned()
        }
    }
}

/// Le bilan d'un import, ce qu'il a laissé de côté compris.
fn imported(stats: &mailimport::import::ImportStats) -> String {
    let mut said = format!(
        "{}, {}, {} déjà là",
        counted(stats.messages_read, "message lu", "messages lus"),
        counted(stats.blobs_created, "nouveau", "nouveaux"),
        stats.duplicates
    );
    for reserve in stats.reserves() {
        said.push_str(" — ");
        said.push_str(&reserve);
    }
    said
}

/// Le corps du job [`Kind::FilterApply`] : le bilan, et la phrase qui le dit.
///
/// Un refus du store — filtre supprimé entre-temps, cible disparue — est une phrase pour
/// l'utilisateur : elle est rendue telle quelle. Tout autre échec est journalisé ici et rendu
/// sans détail, comme pour les autres jobs.
///
/// `push` synchronise un compte : c'est [`sync`], et un paramètre parce qu'elle exige TLS et un
/// secret du trousseau.
fn apply_filter(
    store: &Store,
    id: i64,
    dry_run: bool,
    progress: &Progress,
    push: impl FnOnce(i64) -> Result<String, String>,
) -> Result<(String, mailapi::dto::FilterApplied), String> {
    let filter = mailcore::store::filters::FilterId(id);
    let account = store.filter(filter).ok().flatten().map(|it| it.account);
    // **Refusé avant toute mise en file**, à blanc compris : la synchronisation d'un compte en
    // pause ne fait rien, donc les messages quitteraient la liste sans jamais partir. La règle de
    // `outbox.send`.
    if let Some(account) = account {
        let accounts = store.usable_accounts().map_err(filter_refusal)?;
        if accounts.iter().any(|it| it.id == account && !it.enabled) {
            return Err(
                "le compte de ce filtre est en pause : reconnectez-le dans Paramètres → \
                 Comptes pour appliquer le filtre"
                    .to_owned(),
            );
        }
    }
    let started = now();
    let applied = mailcore::filters::apply_now(store, filter, dry_run, started, progress)
        .map_err(filter_refusal)?;
    let numbers = mailapi::dto::FilterApplied {
        matched: applied.matched,
        staged: applied.staged,
        refused: u64::try_from(applied.refused.len()).unwrap_or(u64::MAX),
        last_refusal: applied.refused.last().map(|it| it.1.clone()),
    };
    // Annulé : rien n'est poussé. La phrase se compose sur ce qui a été **écrit**, pas sur le
    // drapeau — une annulation arrivée après la mise en file laisse des messages hors de la liste.
    if progress.is_cancelled() {
        let said = if dry_run || numbers.staged == 0 {
            "annulé, aucun message n'a bougé".to_owned()
        } else {
            format!(
                "{}{LATER}",
                counted(numbers.staged, "message rangé", "messages rangés")
            )
        };
        return Ok((said, numbers));
    }
    if dry_run {
        return Ok((format!("{}, sans rien ranger", matching(&numbers)), numbers));
    }
    let mut said = counted(numbers.staged, "message rangé", "messages rangés");
    // **Poussé dans le même job**, comme le second passage d'une synchronisation : sans lui, les
    // messages quittaient la liste et attendaient la prochaine arrivée pour partir chez le
    // serveur. Les jobs sont sériels, donc aucune autre synchronisation ne tourne en même temps.
    if numbers.staged > 0
        && let Some(account) = account
    {
        match push(account.0) {
            Ok(_) if progress.is_cancelled() => said.push_str(LATER),
            // **La phrase se compose sur ce qui reste, pas sur le succès de la synchronisation** :
            // elle réussit aussi quand un dossier a refusé, ou quand le compte n'avait rien à
            // synchroniser.
            Ok(_) => match store.filter_leftovers(filter, started) {
                Ok(left) => said.push_str(&pushed(left)),
                Err(source) => {
                    tracing::warn!(%source, "reste d'un filtre illisible");
                    said.push_str(" ici — ce que le fournisseur en a fait n'a pas pu être relu");
                }
            },
            Err(reason) => {
                tracing::warn!(compte = account.0, "application d'un filtre non poussée");
                said.push_str(&format!(
                    " ici — le fournisseur le saura à la prochaine synchronisation ({reason})"
                ));
            }
        }
    }
    Ok((said, numbers))
}

/// La fin d'une phrase « n messages rangés », quand l'annulation a précédé la poussée.
const LATER: &str = " ici — annulé avant de le dire au fournisseur, qui le saura à la prochaine \
                     synchronisation";

/// Ce qu'on dit d'une poussée, sur ce qu'elle a laissé.
fn pushed(left: mailcore::store::filters::Leftovers) -> String {
    if left.waiting == 0 && left.refused == 0 {
        return ", chez le fournisseur aussi".to_owned();
    }
    let mut said = " ici".to_owned();
    if left.waiting > 0 {
        said.push_str(&format!(
            " — {} encore à dire au fournisseur, à la prochaine synchronisation",
            left.waiting
        ));
    }
    if left.refused > 0 {
        said.push_str(&format!(
            " — {} par le fournisseur",
            counted(left.refused, "refusé", "refusés")
        ));
    }
    said
}

/// Synchronise les comptes IMAP actifs. Le corps du job [`Kind::Sync`].
///
/// ## Un compte qui échoue n'arrête pas les autres
///
/// Dix comptes, quatre fournisseurs : il y en aura toujours un qui ne répond pas. Un mot de
/// passe applicatif révoqué chez l'un ne doit pas empêcher les neuf autres de se synchroniser,
/// sinon la synchronisation d'ensemble devient aussi fiable que son maillon le plus faible.
///
/// Le job échoue quand **tous** les comptes ont échoué ; il réussit avec un bilan nuancé
/// sinon. C'est ce qui rend l'état du job utile à un planificateur.
///
/// ## Les messages sont vagues côté client, précis dans le journal
///
/// Même règle que le reste de l'API : un message d'erreur traverse le réseau et finit dans le
/// journal d'un client. Le nom d'hôte et l'identifiant restent donc côté démon
/// (`docs/PRIVACY.md` §8), et le client reçoit de quoi agir sans recevoir de quoi profiler.
///
/// Quand **tous** les dossiers de **tous** les comptes joints ont échoué, aucun n'étant déjà à jour,
/// rien n'a été reçu non plus : [`Synced::barren`], et le job finit en échec.
fn sync(store: &Store, only: Option<i64>, progress: &Progress) -> Synced {
    let (mut hows, mut accounts) = (Vec::new(), Vec::new());
    let said = sync_each(store, only, progress, &mut |account, how, fate| {
        hows.push((account, how));
        accounts.push(AccountFate { account, fate });
    });
    Synced {
        accounts,
        ..weigh(said, &hows)
    }
}

/// Le sort d'un compte dont le secret n'a pas pu être lu ou renouvelé.
pub(crate) fn secret_fate(error: &mailauth::Error, auth: mailcore::AuthKind) -> Fate {
    match (error, auth) {
        (mailauth::Error::Network(_), _) => Fate::Network,
        (mailauth::Error::Tls { .. }, _) => Fate::Insecure,
        (mailauth::Error::Consent { .. }, _)
        | (mailauth::Error::NotFound { .. } | mailauth::Error::Empty, mailcore::AuthKind::OAuth2) => {
            Fate::Access
        }
        (mailauth::Error::NotFound { .. } | mailauth::Error::Empty, _) => Fate::Missing,
        _ => Fate::Other,
    }
}

/// Le sort d'un compte que le serveur n'a pas laissé relever.
pub(crate) fn sync_fate(error: &mailsync::Error, auth: mailcore::AuthKind) -> Fate {
    match (error.unreached(), auth) {
        (mailsync::Unreached::Refused, mailcore::AuthKind::OAuth2) => Fate::Access,
        (mailsync::Unreached::Refused, mailcore::AuthKind::Password) => Fate::Password,
        (mailsync::Unreached::Network, _) => Fate::Network,
        (mailsync::Unreached::Insecure, _) => Fate::Insecure,
        (mailsync::Unreached::Other, _) => Fate::Other,
    }
}

/// Aucun compte n'a pu être relevé : la raison, quand elle est la même pour tous.
fn nobody(fates: &[Fate]) -> &'static str {
    let all = |wanted: &[Fate]| fates.iter().all(|it| wanted.contains(it));
    if all(&[Fate::Network]) {
        "le courrier n'a pas pu être relevé : les serveurs ne répondent pas, vérifiez la connexion à \
         Internet"
    } else if all(&[Fate::Insecure]) {
        "le courrier n'a pas pu être relevé : la connexion sécurisée avec le serveur a échoué"
    } else if all(&[Fate::Password, Fate::Access, Fate::Missing]) {
        "le courrier n'a pas pu être relevé : le mot de passe ou l'autorisation est à redonner"
    } else {
        "le courrier n'a pas pu être relevé : le journal dit pourquoi"
    }
}

/// Le bilan d'une synchronisation, d'après le sort de chaque compte.
fn weigh(said: Result<String, String>, fates: &[(i64, How)]) -> Synced {
    let mut again = Vec::new();
    let mut sound = Vec::new();
    // Un seul compte relevé suffit : « rien n'a pu être relevé » serait faux. Un dossier sauté l'est
    // aussi : le serveur vient de dire qu'il n'a rien de neuf. Sans lui, un dossier refusé pour
    // toujours ferait échouer chaque synchronisation d'une boîte calme.
    let (mut fruitless, mut fruitful) = (false, false);
    for &(account, how) in fates {
        let account = Some(account);
        match how {
            How::Retryable => again.push((account, Missed::Account)),
            How::Final => {}
            How::Reached { missed, nothing } => {
                sound.push((account, Missed::Account));
                if missed {
                    again.push((account, Missed::Folders));
                } else {
                    sound.push((account, Missed::Folders));
                }
                if nothing {
                    fruitless = true;
                } else {
                    fruitful = true;
                }
            }
        }
    }
    if said.is_ok() {
        sound.push((None, Missed::Account));
    }
    Synced {
        said,
        barren: fruitless && !fruitful,
        again,
        sound,
        accounts: Vec::new(),
    }
}

impl Synced {
    /// Le store n'a pas pu être lu : on ne sait pas quels comptes attendent.
    fn store_locked(account: Option<i64>) -> Self {
        Self {
            said: Err(String::new()),
            barren: false,
            again: vec![(account, Missed::Account)],
            sound: Vec::new(),
            accounts: Vec::new(),
        }
    }
}

/// Comment un compte s'en est sorti.
#[derive(Debug, Clone, Copy)]
enum How {
    /// Pas joint, pour une raison qui passe : le réseau, un verrou.
    Retryable,
    /// Pas joint, et insister ferait bloquer le compte : un mot de passe refusé.
    Final,
    /// Joint.
    Reached {
        /// Des dossiers n'ont pas été relevés : ils sont à reprendre.
        missed: bool,
        /// Aucun ne l'a été. La règle est `mailsync::AccountReport::nothing_read`, et elle seule.
        nothing: bool,
    },
}

impl How {
    /// Le sort d'un compte joint, d'après son bilan.
    const fn reached(report: &mailsync::AccountReport) -> Self {
        Self::Reached {
            missed: report.unread > 0,
            nothing: report.nothing_read(),
        }
    }
}

/// Le sort d'un compte qui n'a pas pu être joint.
const fn how(retryable: bool) -> How {
    if retryable {
        How::Retryable
    } else {
        How::Final
    }
}

/// Le corps de [`sync`]. `tell` reçoit le sort de chaque compte.
fn sync_each(
    store: &Store,
    only: Option<i64>,
    progress: &Progress,
    tell: &mut dyn FnMut(i64, How, Fate),
) -> Result<String, String> {
    // Même règle que pour un compte qui ne répond pas, un cran plus tôt : un compte incohérent
    // en base est écarté, les autres se synchronisent. Voir `Store::usable_accounts`.
    let accounts = store.usable_accounts().map_err(|source| {
        tracing::error!(%source, "lecture des comptes");
        "les comptes sont illisibles : le journal dit pourquoi".to_owned()
    })?;

    let wanted: Vec<&mailcore::Account> = accounts
        .iter()
        .filter(|it| it.kind == mailcore::AccountKind::Imap)
        .filter(|it| it.enabled)
        .filter(|it| only.is_none_or(|id| it.id.0 == id))
        .collect();

    if wanted.is_empty() {
        // Pas une erreur : un démon sans compte IMAP est un démon qui sert un corpus importé,
        // et c'est une configuration valide. Le dire est plus utile que d'échouer.
        return Ok("aucun compte IMAP actif à synchroniser".to_owned());
    }

    let mut total = mailsync::AccountReport::default();
    let mut failed = Vec::new();
    let mut cancelled = false;

    for account in &wanted {
        if progress.is_cancelled() {
            cancelled = true;
            break;
        }

        // Le secret est lu **juste avant de s'en servir**, un compte à la fois. Le lire pour
        // tous les comptes d'avance le garderait en mémoire pendant toute la durée du job
        // sans que ça serve à rien.
        let Some(server) = account.server.as_ref() else {
            tracing::warn!(compte = account.id.0, "compte imap sans serveur");
            tell(account.id.0, How::Final, Fate::Other);
            failed.push(Fate::Other);
            continue;
        };
        // Un mot de passe pour un compte `password`, un jeton d'accès rafraîchi pour un compte
        // `oauth2` — **c'est ici que le rafraîchissement OAuth2 a lieu**, dans le trousseau du
        // démon, et pas dans celui de la machine qui a demandé la synchronisation. Un client
        // MCP distant ne voit jamais ni le jeton ni le rafraîchissement.
        let secret = match mailauth::session::secret_for(
            &server.host,
            &server.username,
            server.auth.as_str(),
            now(),
        ) {
            Ok(secret) => secret,
            Err(source) => {
                // L'hôte est dans le journal du démon, pas dans la réponse ; l'identifiant n'est
                // nulle part — `mailauth::Error::NotFound` ne le nomme pas.
                // Un consentement mort n'est pas réessayable : le dire distingue « à relancer
                // plus tard » de « l'utilisateur doit rouvrir son navigateur ».
                tracing::warn!(
                    compte = account.id.0,
                    source = %source.for_log(),
                    reessayable = source.retryable(),
                    "secret indisponible"
                );
                let fate = secret_fate(&source, server.auth);
                tell(account.id.0, how(source.retryable()), fate);
                failed.push(fate);
                continue;
            }
        };

        let credential = mailsync::Credential::for_auth(server.auth, &secret);
        match mailsync::sync_account(store, account, credential, progress) {
            Ok(report) => {
                if !report.cancelled {
                    tell(account.id.0, How::reached(&report), Fate::Read);
                }
                total.stored += report.stored;
                cancelled |= report.cancelled;
                if !report.failures.is_empty() {
                    // Un compte, pas les phrases : chacune commence par le nom du dossier, écrit
                    // par l'utilisateur. La moisson a déjà journalisé chaque échec sous le
                    // numéro du dossier — `docs/PRIVACY.md` §8.
                    tracing::warn!(
                        compte = account.id.0,
                        dossiers = report.unread,
                        "dossiers en échec"
                    );
                }
                // Les dossiers, pas les phrases : une connexion perdue en laisse plusieurs pour une.
                total.unread += report.unread;
                total.missing.extend(report.missing);
                tracing::info!(
                    compte = account.id.0,
                    dossiers = report.folders,
                    evites = report.skipped,
                    recus = report.fetched,
                    nouveaux = report.stored,
                    doublons = report.duplicates,
                    "compte synchronisé"
                );
            }
            Err(source) => {
                // La distinction porte : « à réessayer » veut dire qu'un planificateur peut
                // relancer, et insister sur un mot de passe refusé fait bloquer le compte chez
                // le fournisseur.
                tracing::warn!(
                    compte = account.id.0,
                    reessayable = source.retryable(),
                    // Sans le texte du serveur : il cite souvent une boîte — `docs/PRIVACY.md` §8.
                    source = %source.for_log(),
                    "compte en échec"
                );
                let fate = sync_fate(&source, server.auth);
                tell(account.id.0, how(source.retryable()), fate);
                failed.push(fate);
            }
        }
    }

    if failed.len() == wanted.len() {
        return Err(nobody(&failed).to_owned());
    }

    let interrupted = if cancelled { ", interrompu" } else { "" };
    let notes = match (failed.len(), total.unread) {
        (0, 0) => String::new(),
        (comptes, 0) => format!(", {}", accounts_down(comptes)),
        (0, dossiers) => format!(", {}", folders_down(dossiers)),
        (comptes, dossiers) => {
            format!(", {} et {}", accounts_down(comptes), folders_down(dossiers))
        }
    };
    // Des messages que le serveur a et que l'application ne montre pas : ce n'est pas un échec, et
    // ça ne se tait pas.
    let absent: usize = total.missing.iter().map(|(_, count)| count).sum();
    let absent = if absent > 0 {
        format!(
            ", {} que le serveur n'a pas rendus",
            counted(absent, "message", "messages")
        )
    } else {
        String::new()
    };
    // Ce que chaque compte a reçu, sauté et dédoublonné est au journal, compte par compte.
    let new = if total.stored == 0 {
        "rien de nouveau".to_owned()
    } else {
        counted(total.stored, "nouveau message", "nouveaux messages")
    };
    Ok(format!("{new}{absent}{notes}{interrupted}"))
}

/// L'instant présent en secondes Unix.
///
/// Une horloge remontée avant 1970 rendrait zéro plutôt que de paniquer : une date fausse
/// dans un affichage vaut mieux qu'un démon qui tombe.
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// Le filtre dont l'application panique, dans les tests seulement : aucune entrée connue ne
    /// fait paniquer un job à coup sûr une fois corrigée.
    pub(super) const PANICS: i64 = i64::MIN;

    #[test]
    fn a_job_that_panics_fails_alone_and_the_next_one_runs() {
        let (_dir, jobs) = jobs(Sources::default());
        let broken = jobs
            .enqueue(Kind::FilterApply {
                filter: PANICS,
                dry_run: true,
            })
            .unwrap();
        let next = jobs.enqueue(Kind::Contacts).unwrap();

        // La suivante aboutit : le fil est toujours là.
        assert_eq!(wait_final(&jobs, next).state, State::Done);

        let broken = jobs.get(broken).unwrap();
        assert_eq!(broken.state, State::Failed);
        let said = broken.message.unwrap();
        assert!(said.contains("n'est pas relancée"), "{said}");
        assert!(!said.contains("contenu-de-message"), "{said}");
        // Et rien ne l'a remise en file.
        assert_eq!(jobs.list().len(), 2);
        assert!(
            jobs.settle(Duration::ZERO),
            "un job passe encore pour en cours"
        );
    }

    /// Un registre dont la synchronisation est `harvest`, aux reprises d'une milliseconde.
    fn harvesting(
        harvest: impl Fn(Option<i64>) -> Synced + Send + 'static,
    ) -> (tempfile::TempDir, Jobs) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start_over(
            mailbox,
            root,
            Sources::default(),
            Activity::default(),
            Box::new(move |_, account, _| harvest(account)),
            [Duration::from_millis(1); 3],
        );
        (dir, jobs)
    }

    fn missed() -> Synced {
        Synced {
            said: Err("aucun compte joint".to_owned()),
            ..Synced::store_locked(Some(4))
        }
    }

    fn reached() -> Synced {
        Synced {
            said: Ok("joint".to_owned()),
            barren: false,
            again: Vec::new(),
            sound: vec![(Some(4), Missed::Account), (Some(4), Missed::Folders)],
            accounts: Vec::new(),
        }
    }

    /// Attend que `count` jobs soient connus et finis, puis laisse au fil le temps d'en faire un de
    /// trop.
    fn wait_count(jobs: &Jobs, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(300);
        while jobs.list().len() < count || jobs.list().iter().any(|it| !it.state.is_final()) {
            assert!(Instant::now() < deadline, "{:?}", jobs.list());
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(jobs.list().len(), count, "{:?}", jobs.list());
    }

    #[test]
    fn a_failed_sync_is_tried_again_without_anyone_asking() {
        let calls = AtomicU64::new(0);
        let (_dir, jobs) = harvesting(move |_| match calls.fetch_add(1, Ordering::Relaxed) {
            0 => missed(),
            _ => reached(),
        });
        jobs.enqueue(Kind::Sync { account: Some(4) }).unwrap();
        wait_count(&jobs, 2);
        let list = jobs.list();
        assert_eq!(list[0].state, State::Done);
        assert_eq!(list[0].kind, Kind::Sync { account: Some(4) });
        assert_eq!(list[1].state, State::Failed);
    }

    #[test]
    fn a_sync_that_keeps_failing_is_tried_three_times_and_no_more() {
        let (_dir, jobs) = harvesting(|_| missed());
        jobs.enqueue(Kind::Sync { account: Some(4) }).unwrap();
        wait_count(&jobs, 4);
    }

    #[test]
    fn a_refused_password_is_never_tried_again() {
        let (_dir, jobs) = harvesting(|_| Synced {
            again: Vec::new(),
            ..missed()
        });
        jobs.enqueue(Kind::Sync { account: Some(4) }).unwrap();
        wait_count(&jobs, 1);
        assert!(matches!(how(false), How::Final) && matches!(how(true), How::Retryable));
    }

    /// L'écran distingue un mot de passe refusé d'une coupure : le sort de chaque compte lui parvient,
    /// que la synchronisation ait réussi pour d'autres ou non.
    #[test]
    fn the_fate_of_every_account_reaches_the_client() {
        let accounts = vec![
            AccountFate {
                account: 1,
                fate: Fate::Read,
            },
            AccountFate {
                account: 4,
                fate: Fate::Password,
            },
        ];
        for said in [Ok("rien de nouveau".to_owned()), Err("rien".to_owned())] {
            let told = accounts.clone();
            let (failed, given) = (said.is_err(), said.clone());
            let (_dir, jobs) = harvesting(move |_| Synced {
                said: given.clone(),
                accounts: told.clone(),
                again: Vec::new(),
                ..reached()
            });
            let id = jobs.enqueue(Kind::Sync { account: None }).unwrap();
            let ended = wait_final(&jobs, id);
            assert_eq!(ended.state == State::Failed, failed);
            assert_eq!(ended.accounts, accounts);
        }
    }

    #[test]
    fn a_fate_is_only_what_the_error_says() {
        use mailcore::AuthKind::{OAuth2, Password};
        let refused = mailsync::Error::AuthRefused {
            reason: "[AUTHENTICATIONFAILED] non".to_owned(),
        };
        assert_eq!(sync_fate(&refused, Password), Fate::Password);
        assert_eq!(sync_fate(&refused, OAuth2), Fate::Access);
        let busy = mailsync::Error::AuthRefused {
            reason: "[UNAVAILABLE] plus tard".to_owned(),
        };
        assert_eq!(sync_fate(&busy, Password), Fate::Other);
        let timeout = || std::io::Error::from(std::io::ErrorKind::TimedOut);
        let cut = mailsync::Error::Network(timeout());
        assert_eq!(sync_fate(&cut, Password), Fate::Network);
        let stranger = mailsync::Error::Tls {
            reason: String::new(),
        };
        assert_eq!(sync_fate(&stranger, Password), Fate::Insecure);
        let stranger = mailauth::Error::Tls {
            reason: String::new(),
        };
        assert_eq!(secret_fate(&stranger, OAuth2), Fate::Insecure);

        let cut = mailauth::Error::Network(timeout());
        assert_eq!(secret_fate(&cut, OAuth2), Fate::Network);
        let withdrawn = mailauth::Error::Consent {
            reason: "invalid_grant".to_owned(),
        };
        assert_eq!(secret_fate(&withdrawn, OAuth2), Fate::Access);
        assert_eq!(secret_fate(&mailauth::Error::Empty, OAuth2), Fate::Access);
        assert_eq!(
            secret_fate(&mailauth::Error::Empty, Password),
            Fate::Missing
        );

        // Et la phrase d'un échec complet n'accuse que ce que tous les comptes ont en commun.
        assert!(nobody(&[Fate::Network, Fate::Network]).contains("connexion à Internet"));
        assert!(nobody(&[Fate::Password, Fate::Access]).contains("mot de passe"));
        assert!(nobody(&[Fate::Insecure]).contains("connexion sécurisée"));
        for mixed in [
            &[Fate::Network, Fate::Password][..],
            &[Fate::Other],
            &[Fate::Network, Fate::Other],
        ] {
            let said = nobody(mixed);
            assert!(!said.contains("Internet") && !said.contains("mot de passe"));
        }
    }

    #[test]
    fn a_retry_keeps_its_hour_and_a_success_starts_over() {
        let mut retries = Retries::new(RETRY);
        let start = Instant::now();
        retries.note(&missed(), start);
        // Les échecs des annonces suivantes ne la repoussent pas, et n'usent rien.
        for second in 1..50 {
            retries.note(&missed(), start + Duration::from_secs(second));
        }
        assert_eq!(retries.next(), Some(start + RETRY[0]));
        let mut at = start;
        for wait in RETRY {
            assert_eq!(retries.next(), Some(at + wait));
            assert!(retries.take_due(at).is_empty(), "avant l'heure");
            at += wait;
            assert_eq!(retries.take_due(at), [Some(4)]);
            retries.note(&missed(), at);
        }
        assert_eq!(retries.next(), None, "une quatrième reprise");
        retries.note(&reached(), at);
        retries.note(&missed(), at);
        assert_eq!(retries.next(), Some(at + RETRY[0]));
    }

    #[test]
    fn one_account_whose_folders_all_failed_does_not_hide_what_another_received() {
        let reached = |folders, unread| {
            How::reached(&mailsync::AccountReport {
                folders,
                unread,
                ..Default::default()
            })
        };
        let barren = |fates: &[(i64, How)]| weigh(Ok(String::new()), fates).barren;
        assert!(barren(&[(1, reached(3, 3))]));
        assert!(barren(&[(1, reached(3, 3)), (2, reached(1, 1))]));
        assert!(barren(&[(1, How::Retryable), (2, reached(1, 1))]));
        // Le contrôle inverse : un compte relevé, dans les deux ordres, et rien à lire du tout.
        assert!(!barren(&[(1, reached(5, 0)), (2, reached(1, 1))]));
        assert!(!barren(&[(1, reached(1, 1)), (2, reached(5, 0))]));
        assert!(!barren(&[(1, reached(3, 2))]));
        assert!(!barren(&[(1, reached(0, 0))]));
        // Celui qui a échoué est repris quand même, et lui seul.
        let synced = weigh(Ok(String::new()), &[(1, reached(5, 0)), (2, reached(1, 1))]);
        assert_eq!(synced.again, [(Some(2), Missed::Folders)]);
    }

    #[test]
    fn a_folder_always_refused_does_not_fail_a_mailbox_that_is_up_to_date() {
        // Trente dossiers, vingt-neuf sautés, un refusé : la boîte est à jour, à un dossier près.
        let report = |skipped, unread| mailsync::AccountReport {
            folders: 30,
            skipped,
            unread,
            ..Default::default()
        };
        let weighed = |report: &_| weigh(Ok(String::new()), &[(4, How::reached(report))]);
        let synced = weighed(&report(29, 1));
        assert!(!synced.barren, "« rien n'a pu être relevé » est faux");
        // Le dossier est repris quand même.
        assert_eq!(synced.again, [(Some(4), Missed::Folders)]);
        // Le contrôle inverse : aucun sauté, aucun relevé.
        assert!(weighed(&report(0, 30)).barren);
        // Et une connexion perdue au premier dossier : une phrase pour lui, une pour les vingt-neuf
        // jamais essayés. Compter les phrases disait que quelque chose avait été relevé.
        let lost = mailsync::AccountReport {
            failures: vec!["perdue".to_owned(); 2],
            ..report(0, 30)
        };
        assert!(weighed(&lost).barren);
    }

    #[test]
    fn a_sync_that_brought_nothing_from_any_folder_is_not_done() {
        let (_dir, jobs) = harvesting(|_| Synced {
            said: Ok("rien de nouveau, 3 dossiers en échec".to_owned()),
            barren: true,
            ..reached()
        });
        let id = jobs.enqueue(Kind::Sync { account: Some(4) }).unwrap();
        let ended = wait_final(&jobs, id);
        assert_eq!(ended.state, State::Failed);
        assert!(ended.message.unwrap().contains("3 dossiers en échec"));
    }

    #[test]
    fn a_job_on_a_store_migrated_by_a_newer_binary_names_the_update() {
        let (dir, jobs) = harvesting(|_| reached());
        let newer = rusqlite::Connection::open(dir.path().join("index.sqlite")).unwrap();
        let ours: u32 = newer
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        newer.pragma_update(None, "user_version", ours + 1).unwrap();
        let id = jobs.enqueue(Kind::Sync { account: Some(4) }).unwrap();
        let ended = wait_final(&jobs, id);
        assert_eq!(ended.state, State::Failed);
        assert!(ended.message.unwrap().contains("mis à jour"));
        // Et rien n'est repris : seul un redémarrage y change quelque chose.
        wait_count(&jobs, 1);
    }

    #[test]
    fn a_pass_that_panics_leaves_the_others_their_turn() {
        assert_eq!(shielded("essai", || Ok(3)), Ok(3));
        assert_eq!(
            shielded::<u64>("essai", || panic!("panique voulue par le test")),
            Err(())
        );
    }

    #[test]
    fn a_job_the_worker_never_receives_does_not_stay_queued() {
        // Sans son fil, la file refuse ; l'entrée, elle, restait « en file » pour toujours, et
        // `watch::covered` y voyait la synchronisation à venir de chaque arrivée.
        let (queue, receiver) = mpsc::channel();
        drop(receiver);
        let jobs = Jobs {
            inner: Arc::default(),
            next_id: Arc::new(AtomicU64::new(1)),
            queue,
            sources: Arc::default(),
            activity: Activity::default(),
            closed: Arc::default(),
        };
        assert!(matches!(
            jobs.enqueue(Kind::Sync { account: Some(4) }),
            Err(StartError::WorkerGone)
        ));
        assert!(jobs.list().is_empty(), "{:?}", jobs.list());
        assert!(!crate::watch::covered(&jobs.list(), 4));
    }

    /// Un store avec un compte, deux messages d'un expéditeur dans la boîte de réception, et un
    /// filtre qui les range. Rend le store, le compte et le filtre.
    fn filtered() -> (tempfile::TempDir, Store, mailcore::AccountId, i64) {
        use mailcore::store::filters::{Condition, Field, FilterSpec, Operator};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let writer = store.writer().unwrap();
        let account = writer
            .upsert_imap_account(
                "marie@exemple.fr",
                &mailcore::Server {
                    host: "imap.exemple.invalid".to_owned(),
                    port: 993,
                    username: "marie@exemple.fr".to_owned(),
                    auth: mailcore::AuthKind::Password,
                    security: mailcore::Security::Tls,
                },
            )
            .unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", mailcore::FolderKind::Inbox)
            .unwrap();
        let target = writer
            .upsert_folder(account, "Lettres", mailcore::FolderKind::Other)
            .unwrap();
        for folder in [inbox, target] {
            writer
                .set_sync_state(
                    folder,
                    &mailcore::SyncState {
                        uidvalidity: Some(7),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        for uid in 1..=2_u32 {
            let raw = format!("From: lettre@exemple.fr\r\nSubject: n{uid}\r\n\r\ncorps\r\n");
            let blob = store.blobs().put(raw.as_bytes()).unwrap().hash;
            let (id, _) = writer
                .insert_message(&mailcore::NewMessage {
                    blob,
                    rfc822_id: None,
                    date: 1_000,
                    from_addr: "lettre@exemple.fr",
                    from_name: None,
                    subject: "lettre",
                    size: raw.len() as u64,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(id, inbox, 1_000, mailcore::MessageFlags::empty())
                .unwrap();
            writer
                .record_copy(&mailcore::RemoteCopy {
                    folder: inbox,
                    uid,
                    message: id,
                    flags: mailcore::MessageFlags::empty(),
                    modseq: None,
                })
                .unwrap();
        }
        writer.commit().unwrap();
        let filter = store
            .save_filter(
                None,
                &FilterSpec {
                    account,
                    name: "Lettres".to_owned(),
                    enabled: true,
                    match_all: true,
                    conditions: vec![Condition {
                        field: Field::From,
                        operator: Operator::Is,
                        value: "lettre@exemple.fr".to_owned(),
                    }],
                    target,
                },
                1_000,
            )
            .unwrap();
        (dir, store, account, filter.id.0)
    }

    #[test]
    fn applying_a_filter_says_pushed_only_when_nothing_is_left() {
        // Une synchronisation « réussie » qui n'a rien poussé : un dossier en échec n'est compté
        // que dans son texte, que l'application du filtre jetait.
        let (_dir, store, _, filter) = filtered();
        let (said, numbers) = apply_filter(&store, filter, false, &Progress::new(), |_| {
            Ok("rien de nouveau, 1 dossier en échec".to_owned())
        })
        .unwrap();
        assert_eq!(numbers.staged, 2, "{said}");
        assert!(!said.contains("fournisseur aussi"), "{said}");
        assert!(said.contains("2 encore à dire"), "{said}");

        // Une partie refusée, le reste parti.
        let (_dir, store, _, filter) = filtered();
        let (said, _) = apply_filter(&store, filter, false, &Progress::new(), |_| {
            let rows = store.all_moves().unwrap();
            store.refuse_moves(&rows[..1], "non", now()).unwrap();
            store.cancel_move(rows[1].id).unwrap();
            Ok(String::new())
        })
        .unwrap();
        assert!(!said.contains("fournisseur aussi"), "{said}");
        assert!(
            said.contains("1 refusé par") && !said.contains("encore"),
            "{said}"
        );

        // Le contrôle inverse : tout est parti, et la phrase le dit.
        let (_dir, store, _, filter) = filtered();
        let (said, _) = apply_filter(&store, filter, false, &Progress::new(), |_| {
            for row in store.all_moves().unwrap() {
                store.cancel_move(row.id).unwrap();
            }
            Ok(String::new())
        })
        .unwrap();
        assert!(
            said.contains("2 messages rangés, chez le fournisseur aussi"),
            "{said}"
        );
    }

    #[test]
    fn a_filter_on_a_paused_account_moves_nothing_and_says_why() {
        let (_dir, store, account, filter) = filtered();
        let writer = store.writer().unwrap();
        writer.set_account_enabled(account, false).unwrap();
        writer.commit().unwrap();
        for dry_run in [true, false] {
            let refused = apply_filter(&store, filter, dry_run, &Progress::new(), |_| {
                panic!("rien à pousser pour un compte en pause")
            })
            .unwrap_err();
            assert!(refused.contains("en pause"), "{refused}");
        }
        assert!(
            store.all_moves().unwrap().is_empty(),
            "des messages ont quitté la liste"
        );
    }

    #[test]
    fn a_draft_shows_its_shape_and_never_its_values_when_debugged() {
        let draft = Draft(mailcore::store::filters::FilterSpec {
            account: mailcore::AccountId(3),
            name: "Nom-Secret".to_owned(),
            enabled: true,
            match_all: true,
            conditions: vec![mailcore::store::filters::Condition {
                field: mailcore::store::filters::Field::From,
                operator: mailcore::store::filters::Operator::Is,
                value: "valeur-secrete@exemple.fr".to_owned(),
            }],
            target: mailcore::FolderId(9),
        });
        let shown = format!("{draft:?}");
        assert!(shown.contains("conditions: 1"), "{shown}");
        assert!(!shown.contains("ecret"), "{shown}");
    }

    /// Attend qu'un job atteigne un état final, ou abandonne.
    fn wait_final(jobs: &Jobs, id: u64) -> Snapshot {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let snapshot = jobs.get(id).expect("le job existe");
            if snapshot.state.is_final() {
                return snapshot;
            }
            assert!(Instant::now() < deadline, "le job n'a jamais fini");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Un registre monté sur un store vide et jetable.
    fn jobs(sources: Sources) -> (tempfile::TempDir, Jobs) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        (dir, Jobs::start(mailbox, root, sources))
    }

    /// Quarante mises à jour après lecture de PDF — un long rattrapage — ne poussent pas hors de
    /// l'historique le bilan d'un import : le registre n'en garde qu'une de finie.
    #[test]
    fn many_follows_keep_one_in_the_history_and_push_nothing_out() {
        let (_dir, jobs) = jobs(Sources::default());
        let index = jobs.enqueue(Kind::Index).unwrap();
        wait_final(&jobs, index);
        for _ in 0..40 {
            let id = jobs.follow().expect("rien ne couvrait cette mise à jour");
            wait_final(&jobs, id);
        }
        let listed = jobs.list();
        assert!(
            listed.iter().any(|job| job.id == index),
            "le bilan a été évincé"
        );
        let follows = listed.iter().filter(|job| job.kind == Kind::Follow).count();
        assert!(follows <= 2, "{follows} mises à jour gardées");
    }

    /// Une mise à jour ou une réindexation **en file** couvre la suivante ; en cours, non — elle a
    /// peut-être déjà lu les messages —, et une moisson jamais.
    #[test]
    fn only_a_queued_job_covers_a_follow() {
        let (_dir, jobs) = jobs(Sources::default());
        let registry = |state: State, kind: Kind| {
            let mut registry = jobs.lock();
            registry.clear();
            registry.push(Entry {
                snapshot: Snapshot {
                    id: 999,
                    kind,
                    state,
                    done: 0,
                    total: 0,
                    message: None,
                    queued_at: 0,
                    finished_at: None,
                    filter: None,
                    accounts: Vec::new(),
                },
                progress: None,
                draft: None,
            });
        };
        registry(State::Queued, Kind::Index);
        assert_eq!(jobs.follow(), None);
        registry(State::Queued, Kind::Follow);
        assert_eq!(jobs.follow(), None);
        // Le contrôle inverse : en cours, la même mise à jour ne couvre rien.
        registry(State::Running, Kind::Follow);
        assert!(jobs.follow().is_some());
        // Et une moisson, même en file, ne couvre rien : elle peut échouer avant son index.
        registry(State::Queued, Kind::Sync { account: None });
        assert!(jobs.follow().is_some());
    }

    #[test]
    fn an_index_job_runs_and_reports_a_summary() {
        let (_dir, jobs) = jobs(Sources::default());
        let id = jobs.enqueue(Kind::Index).unwrap();
        let snapshot = wait_final(&jobs, id);
        assert_eq!(snapshot.state, State::Done, "{snapshot:?}");
        assert!(snapshot.message.unwrap().contains("indexés"));
        assert!(snapshot.finished_at.is_some());
    }

    #[test]
    fn indexing_makes_search_available_without_a_restart() {
        // La raison d'être du rechargement : le démon a ouvert sa boîte avant que l'index
        // existe, et doit pouvoir chercher après l'avoir construit.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start(Arc::clone(&mailbox), root, Sources::default());

        let id = jobs.enqueue(Kind::Index).unwrap();
        assert_eq!(wait_final(&jobs, id).state, State::Done);

        let available = mailbox
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .search_available();
        assert!(available, "la recherche n'est pas revenue après indexation");
    }

    #[test]
    fn an_import_without_declared_sources_is_refused_with_a_useful_message() {
        // Fail closed : sans `--profile`, aucun import n'est possible.
        let (_dir, jobs) = jobs(Sources::default());
        let error = jobs
            .enqueue(Kind::Import {
                source: 0,
                dry_run: false,
                include_feeds: false,
                include_orphans: false,
            })
            .unwrap_err();
        assert!(matches!(error, StartError::NoSources));
        assert!(error.to_string().contains("--profile"));
    }

    #[test]
    fn a_client_cannot_reach_a_source_the_operator_did_not_declare() {
        let (_dir, jobs) = jobs(Sources::new(vec![Utf8PathBuf::from("/un/profil")]));
        assert!(matches!(
            jobs.enqueue(Kind::Import {
                source: 7,
                dry_run: false,
                include_feeds: false,
                include_orphans: false
            })
            .unwrap_err(),
            StartError::UnknownSource(1)
        ));
    }

    #[test]
    fn a_failing_job_says_so_without_leaking_a_path() {
        // Le profil déclaré n'existe pas : l'import échoue, et le message qui part vers le
        // client ne recopie pas le chemin.
        let (_dir, jobs) = jobs(Sources::new(vec![Utf8PathBuf::from(
            "/un/profil/qui/nexiste/pas/secret",
        )]));
        let id = jobs
            .enqueue(Kind::Import {
                source: 0,
                dry_run: false,
                include_feeds: false,
                include_orphans: false,
            })
            .unwrap();

        let snapshot = wait_final(&jobs, id);
        assert_eq!(snapshot.state, State::Failed);
        let message = snapshot.message.unwrap();
        assert!(!message.contains("secret"), "chemin fuité : {message}");
        assert!(!message.contains('/'), "chemin fuité : {message}");
    }

    #[test]
    fn a_queued_job_can_be_cancelled_before_it_ever_runs() {
        let (_dir, jobs) = jobs(Sources::default());
        // Mis en file puis annulé immédiatement : la course est réelle, donc on accepte les
        // deux issues — annulé sans démarrer, ou terminé avant qu'on ait pu l'annuler.
        let id = jobs.enqueue(Kind::Thread).unwrap();
        jobs.cancel(id);
        let snapshot = wait_final(&jobs, id);
        assert!(
            matches!(snapshot.state, State::Cancelled | State::Done),
            "{snapshot:?}"
        );
    }

    #[test]
    fn closing_stops_the_running_job_drops_the_waiting_one_and_refuses_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start(Arc::clone(&mailbox), root, Sources::default());

        // Une indexation finit par remonter l'index de la boîte : tenir la boîte la fait durer
        // autant que le test en a besoin, sans courir après un job qui finit vite.
        let held = mailbox.lock().unwrap();
        let running = jobs.enqueue(Kind::Index).unwrap();
        let deadline = Instant::now() + Duration::from_secs(300);
        while jobs.get(running).unwrap().state != State::Running {
            assert!(Instant::now() < deadline, "le job n'a pas démarré");
            std::thread::sleep(Duration::from_millis(5));
        }
        let waiting = jobs.enqueue(Kind::Contacts).unwrap();

        jobs.close();
        assert_eq!(jobs.get(waiting).unwrap().state, State::Cancelled);
        assert!(matches!(
            jobs.enqueue(Kind::Contacts),
            Err(super::StartError::Stopping)
        ));
        // Le contrôle : l'attente voit bien le job qui tourne, et rend la main à son échéance.
        assert!(!jobs.settle(Duration::from_millis(100)));

        drop(held);
        assert!(jobs.settle(Duration::from_secs(300)));
        assert_eq!(jobs.get(running).unwrap().state, State::Cancelled);
    }

    #[test]
    fn cancelling_a_finished_job_is_not_an_error() {
        // Une course perdue par le client, pas une faute. Lui rendre une erreur l'obligerait
        // à la traiter pour rien.
        let (_dir, jobs) = jobs(Sources::default());
        let id = jobs.enqueue(Kind::Index).unwrap();
        let done = wait_final(&jobs, id);
        assert_eq!(done.state, State::Done);

        let after = jobs.cancel(id).expect("le job existe encore");
        assert_eq!(after.state, State::Done, "l'état a été réécrit");
    }

    #[test]
    fn the_activity_count_returns_to_zero_whatever_the_ending_and_each_end_is_heard() {
        // Ce que la passe de fond des vecteurs lit : un compteur qui resterait au-dessus de zéro
        // la bloquerait pour toujours. Un job réussi, un job échoué, un job annulé en file.
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let activity = Activity::default();
        let heard = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&heard);
        activity.listen(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let jobs = Jobs::start_with(
            mailbox,
            root,
            Sources::new(vec![Utf8PathBuf::from("/un/profil/qui/nexiste/pas")]),
            activity.clone(),
        );

        let done = jobs.enqueue(Kind::Index).unwrap();
        let failed = jobs
            .enqueue(Kind::Import {
                source: 0,
                dry_run: false,
                include_feeds: false,
                include_orphans: false,
            })
            .unwrap();
        let cancelled = jobs.enqueue(Kind::Thread).unwrap();
        jobs.cancel(cancelled);
        for id in [done, failed, cancelled] {
            wait_final(&jobs, id);
        }
        // Le dernier décompte suit l'état final de très près : on lui laisse le temps.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while (activity.active() != 0 || heard.load(Ordering::SeqCst) < 3)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(activity.active(), 0);
        assert_eq!(heard.load(Ordering::SeqCst), 3);

        // Le contrôle inverse : tenu, il compte — comme tenu, pas comme job.
        let held = activity.hold();
        assert_eq!(activity.active(), 1);
        assert_eq!((activity.jobs(), activity.held()), (0, 1));
        drop(held);
        assert_eq!(activity.active(), 0);
        assert_eq!((activity.jobs(), activity.held()), (0, 0));
    }

    #[test]
    fn cancelling_an_unknown_job_yields_nothing() {
        let (_dir, jobs) = jobs(Sources::default());
        assert!(jobs.cancel(9_999).is_none());
    }

    #[test]
    fn an_import_says_what_it_left_behind() {
        let mut stats = mailimport::import::ImportStats {
            messages_read: 3,
            ..Default::default()
        };
        assert!(!imported(&stats).contains('—'));
        stats.oversized = 1;
        stats.aborted_files = 2;
        let said = imported(&stats);
        assert!(said.contains("1 message trop gros"), "{said}");
        assert!(said.contains("2 dossiers abandonnés"), "{said}");
    }

    #[test]
    fn jobs_run_one_at_a_time_and_in_order() {
        let (_dir, jobs) = jobs(Sources::default());
        let ids: Vec<u64> = (0..5)
            .map(|index| {
                jobs.enqueue(if index % 2 == 0 {
                    Kind::Index
                } else {
                    Kind::Thread
                })
                .unwrap()
            })
            .collect();

        for id in &ids {
            assert_eq!(wait_final(&jobs, *id).state, State::Done);
        }

        // Aucun chevauchement possible : les fins sont non décroissantes dans l'ordre de
        // mise en file, parce qu'un seul fil les exécute.
        let finished: Vec<i64> = ids
            .iter()
            .map(|id| jobs.get(*id).unwrap().finished_at.unwrap())
            .collect();
        assert!(
            finished.windows(2).all(|pair| pair[0] <= pair[1]),
            "les jobs se sont chevauchés : {finished:?}"
        );
    }

    #[test]
    fn the_listing_is_newest_first() {
        let (_dir, jobs) = jobs(Sources::default());
        let first = jobs.enqueue(Kind::Index).unwrap();
        let second = jobs.enqueue(Kind::Thread).unwrap();
        wait_final(&jobs, second);

        let listed = jobs.list();
        assert_eq!(listed[0].id, second);
        assert_eq!(listed[1].id, first);
    }

    #[test]
    fn the_history_is_bounded_but_never_forgets_a_live_job() {
        let (_dir, jobs) = jobs(Sources::default());
        for _ in 0..(HISTORY + 10) {
            let id = jobs.enqueue(Kind::Thread).unwrap();
            wait_final(&jobs, id);
        }
        let listed = jobs.list();
        assert!(
            listed.len() <= HISTORY + 1,
            "historique non borné : {}",
            listed.len()
        );
        assert!(listed.iter().all(|snapshot| snapshot.state.is_final()));
    }

    #[test]
    fn pruning_keeps_running_jobs_whatever_the_history_holds() {
        // Vérifié sur la fonction directement : provoquer trente-trois jobs terminés **plus**
        // un job en cours au bon moment est une course qu'on ne veut pas écrire.
        let mut registry: Vec<Entry> = (0..HISTORY + 5)
            .map(|index| Entry {
                snapshot: Snapshot {
                    id: index as u64,
                    kind: Kind::Index,
                    state: if index == 0 {
                        State::Running
                    } else {
                        State::Done
                    },
                    done: 0,
                    total: 0,
                    message: None,
                    queued_at: 0,
                    finished_at: None,
                    filter: None,
                    accounts: Vec::new(),
                },
                progress: None,
                draft: None,
            })
            .collect();

        prune(&mut registry);
        assert!(
            registry.iter().any(|entry| entry.snapshot.id == 0),
            "un job en cours a été évincé"
        );
        assert_eq!(
            registry
                .iter()
                .filter(|entry| entry.snapshot.state.is_final())
                .count(),
            HISTORY
        );
    }
}
