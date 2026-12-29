//! Le veilleur : le courrier arrive sans qu'on demande (RFC 2177).
//!
//! ## Ce que `IDLE` est, et ce qu'il n'est pas
//!
//! C'est **du confort par-dessus un mécanisme**, pas le mécanisme. La synchronisation reste
//! celle des jobs — `Kind::Sync` — et tout ce que fait ce module est de la déclencher plus tôt
//! qu'une échéance. C'est pour ça qu'un serveur sans `IDLE`, ou un `IDLE` qui tombe en panne,
//! ne fait rien perdre : l'échéance, elle, arrive toujours.
//!
//! Cette hiérarchie décide de tout le reste du module. Un veilleur ne synchronise pas
//! lui-même, il **met un job en file** ; il ne tient aucun verrou du store ; et il a le droit
//! d'échouer en silence relatif — un compte dont le veilleur est tombé se synchronise encore à
//! l'échéance.
//!
//! ## Chaque connexion commence par une synchronisation
//!
//! `IDLE` dit ce qui arrive **pendant** qu'on écoute, jamais ce qui est arrivé avant. Au
//! lancement, et après chaque reconnexion, le veilleur met donc une synchronisation en file
//! avant de se mettre en attente — une seule. Jusqu'au 2026-10-20, il ne le faisait pas : le
//! courrier reçu application fermée attendait l'échéance, et une session de moins de
//! vingt-quatre minutes ne le voyait jamais.
//!
//! ## Un dossier, pas quatre-vingts
//!
//! `IDLE` ne rapporte que la **boîte sélectionnée**. Surveiller les 80 dossiers du corpus
//! demanderait 80 connexions simultanées, là où Gmail en accorde une quinzaine par compte. Le
//! veilleur surveille donc l'`INBOX`, et une arrivée y déclenche une synchronisation du compte
//! **entier** — ce qui rattrape les autres dossiers.
//!
//! Ce n'est pas un compromis regrettable : le courrier qui arrive arrive dans l'`INBOX`, et le
//! reste — un message classé par une règle du serveur, un brouillon écrit sur un téléphone —
//! n'a aucune raison d'être vu à la seconde.
//!
//! ## Pourquoi un fil par compte, et pas de l'async
//!
//! Une connexion en `IDLE` est bloquée sur une lecture presque tout le temps. C'est le cas
//! d'usage exact d'un fil : dix comptes font dix fils qui ne consomment rien. Les passer en
//! async demanderait un client IMAP async, donc une deuxième implémentation du protocole à
//! côté de celle que la moisson utilise — deux analyseurs pour le même serveur finiraient par
//! ne plus lire la même chose.
//!
//! ## La reconnexion est bornée par une attente qui croît
//!
//! Un veilleur qui se reconnecte en boucle serrée devant un serveur qui refuse est ce qui fait
//! bloquer un compte chez un fournisseur. L'attente double à chaque échec jusqu'à un plafond,
//! et c'est une protection de l'utilisateur, pas une politesse.
//!
//! Elle repart du début quand la session interrompue avait **duré** ([`wait_after`]) : une coupure
//! après trois heures d'écoute n'est pas un refus. Une panique, elle, compte comme un refus
//! immédiat.
//!
//! ## Les comptes se relisent
//!
//! Le fil de supervision relit les comptes quand le store a changé, et compare : un compte ajouté
//! est surveillé, un compte oublié est déconnecté, un compte dont le serveur a changé est repris
//! avec le nouveau. Jusqu'au 2026-12-22, la liste était celle du démarrage : vide à la première
//! utilisation, elle le restait jusqu'au redémarrage.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use camino::Utf8Path;
use mailapi::dto::Fate;
use mailcore::{Account, AccountKind, AuthKind, Store};

use crate::jobs::{Jobs, Kind};

/// Tranche d'attente d'un `IDLE`.
///
/// C'est la latence d'arrêt du démon : le fil ne regarde le drapeau d'arrêt qu'entre deux
/// tranches. Cinq secondes est le compromis — assez court pour qu'un arrêt soit immédiat aux
/// yeux d'un opérateur, assez long pour que le réveil soit un appel système toutes les cinq
/// secondes et rien de plus.
const TICK: Duration = Duration::from_secs(5);

/// Durée maximale d'un `IDLE` avant de le renouveler.
///
/// La RFC 2177 §3 demande de ressortir de l'`IDLE` **au moins toutes les 29 minutes** : au-delà,
/// un serveur a le droit de considérer la connexion morte et de raccrocher. Vingt-quatre
/// minutes laissent une marge pour une connexion lente sans jamais frôler la limite.
const REARM: Duration = Duration::from_secs(24 * 60);

/// Attente avant de reconnecter après un échec, et son plafond.
///
/// Trente secondes au premier échec, puis le double à chaque fois, jusqu'à un quart d'heure.
/// Un serveur qui refuse refuse en général pour une raison qui ne se règle pas en une seconde —
/// un jeton à renouveler, une panne du fournisseur — et insister est le meilleur moyen de faire
/// bloquer le compte.
const BACKOFF: Duration = Duration::from_secs(30);
const BACKOFF_CAP: Duration = Duration::from_secs(15 * 60);

/// À partir de quelle durée une session interrompue avait marché.
///
/// Cinq minutes, comptées **après** l'authentification : un serveur qui accepte la connexion puis
/// se tait fait échouer la session au bout de deux délais de lecture de deux minutes, et ce n'est
/// pas une veille qui a tenu.
const HELD: Duration = Duration::from_secs(5 * 60);

/// À quelle fréquence le superviseur demande si le store a changé.
///
/// Cinq secondes, et la question est un `PRAGMA data_version` : les comptes ne sont relus que s'il
/// a bougé.
const REREAD: Duration = Duration::from_secs(5);

/// Combien de temps l'arrêt attend les veilleurs.
///
/// Un veilleur en attente sort en une tranche. Un veilleur bloqué sur un serveur muet, lui, tient
/// jusqu'à deux minutes ; il n'écrit rien nulle part, donc l'abandonner ne perd rien.
const STOP_PATIENCE: Duration = Duration::from_secs(20);

/// Ce qui surveille un compte jusqu'à ce que son drapeau soit posé : [`watch`], ou un essai.
type Hold = dyn Fn(&Account, &Jobs, &AtomicBool) + Send + Sync;

/// Plancher entre deux mises en attente `IDLE`.
///
/// Une seconde. Il ne sert que face à un serveur qui annoncerait quelque chose à chaque `IDLE` :
/// sans lui, la boucle tournerait à la vitesse du réseau et le fournisseur y verrait un client
/// qui le martèle. En régime normal une annonce est rare, et ce plancher ne coûte rien.
const MIN_ARM: Duration = Duration::from_secs(1);

/// Les veilleurs en cours, un par compte.
///
/// La structure ne sert qu'à les tenir en vie et à les arrêter : tout ce qu'ils font passe par
/// [`Jobs`].
pub struct Watchers {
    stop: Arc<AtomicBool>,
    /// Le fil de supervision, qui possède et joint ceux des comptes.
    supervisor: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Watchers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watchers")
            .field("en_vie", &self.supervisor.lock().is_ok_and(|s| s.is_some()))
            .finish()
    }
}

impl Watchers {
    /// Démarre un veilleur par compte IMAP actif.
    ///
    /// Aucun compte synchronisable n'est **pas** une erreur, et c'est dit dans le journal : un
    /// démon ouvert sur un store importé d'un profil Thunderbird n'a aucun compte IMAP, et il
    /// doit servir quand même.
    ///
    /// ## Rien de tout ça n'a lieu sur le chemin de démarrage
    ///
    /// La fonction **rend la main tout de suite** : un fil de supervision lit les comptes, puis
    /// démarre les veilleurs. Lire les comptes demande d'ouvrir le store une seconde fois —
    /// pragmas et contrôle de migration compris — et le critère 1 de `docs/PHASE-1.md` donne
    /// 400 ms à la coquille pour devenir utilisable. Un travail qui n'a aucune raison d'être
    /// fait avant la première image ne doit pas l'être.
    #[must_use]
    pub fn start(store: &Utf8Path, jobs: Jobs) -> Self {
        Self::start_with(store, jobs, REREAD, Arc::new(watch))
    }

    /// [`Self::start`], avec la cadence de relecture et ce qui surveille un compte.
    ///
    /// [`session`] exige TLS et un secret du trousseau : sans cette couture, la règle « un compte
    /// ajouté est surveillé » n'aurait aucun test.
    fn start_with(store: &Utf8Path, jobs: Jobs, every: Duration, hold: Arc<Hold>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let supervisor_stop = Arc::clone(&stop);
        let root = store.to_owned();

        let started = std::thread::Builder::new()
            .name("mailcore-veille".to_owned())
            .spawn(move || supervise(&root, &jobs, &supervisor_stop, every, &hold));
        let supervisor = match started {
            Ok(handle) => Some(handle),
            // Ne pas pouvoir créer un fil est une panne du système. Les comptes se
            // synchroniseront à la demande comme avant : c'est exactement la raison pour
            // laquelle `IDLE` est du confort.
            Err(source) => {
                tracing::error!(%source, "veille non démarrée");
                None
            }
        };
        Self {
            stop,
            supervisor: std::sync::Mutex::new(supervisor),
        }
    }

    /// Vrai tant que personne n'a demandé l'arrêt.
    #[must_use]
    pub fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    /// Demande l'arrêt sans attendre les fils.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // Le superviseur dort entre deux relectures ; réveillé, il prévient chaque veilleur.
        if let Ok(supervisor) = self.supervisor.lock()
            && let Some(handle) = supervisor.as_ref()
        {
            handle.thread().unpark();
        }
    }

    /// Demande l'arrêt et attend que les fils sortent.
    ///
    /// Un veilleur en attente sort à la fin de sa tranche ([`TICK`]). Le reste — une connexion en
    /// cours, un serveur muet — est attendu au plus [`STOP_PATIENCE`], puis abandonné.
    ///
    /// Par `&self` : les veilleurs sont partagés avec l'API, qui les garde en vie — voir
    /// `Service`. Appelé deux fois, le second appel n'attend rien.
    pub fn stop(&self) {
        self.halt();
        let handle = self
            .supervisor
            .lock()
            .ok()
            .and_then(|mut supervisor| supervisor.take());
        if let Some(handle) = handle {
            let deadline = Instant::now() + STOP_PATIENCE;
            while !handle.is_finished() {
                if Instant::now() >= deadline {
                    tracing::warn!("un veilleur attend encore un serveur : il est abandonné");
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Un superviseur qui a paniqué ne doit pas empêcher le démon de s'arrêter.
            drop(handle.join());
        }
        tracing::info!("veille arrêtée");
    }
}

/// Un veilleur en cours : le serveur qu'il surveille, son drapeau d'arrêt, son fil.
struct Held {
    server: mailcore::Server,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

/// Tient un veilleur par compte à surveiller, et les joint à l'arrêt.
///
/// Vit dans son propre fil pour que [`Watchers::start`] ne lise pas le store avant la première
/// image de la coquille.
fn supervise(store: &Utf8Path, jobs: &Jobs, stop: &AtomicBool, every: Duration, hold: &Arc<Hold>) {
    // Ouvert **une fois** : `data_version` ne se compare qu'à elle-même, sur une même connexion.
    // Et redemandé tant qu'il ne s'ouvre pas : une panne passagère au démarrage laissait tous les
    // comptes sans veille jusqu'au redémarrage.
    let mut unreadable = false;
    let store = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match Store::open(store) {
            Ok(store) => break store,
            Err(source) => say_unreadable(&source, &mut unreadable),
        }
        std::thread::park_timeout(every);
    };
    let mut held: HashMap<i64, Held> = HashMap::new();
    // Ceux qu'on a priés de sortir. Les attendre ici retarderait les autres comptes.
    let mut leaving: Vec<JoinHandle<()>> = Vec::new();
    let mut seen: Option<i64> = None;

    // L'arrêt est relu avant chaque lecture : un démon qui démarre et s'arrête aussitôt n'ouvre
    // pas cinq connexions IMAP pour les fermer salement.
    while !stop.load(Ordering::Relaxed) {
        leaving.retain(|it| !it.is_finished());
        // La version **avant** les comptes : une écriture entre les deux fait relire une fois de
        // trop, l'ordre inverse la perdrait.
        match store.data_version() {
            Ok(version) if seen == Some(version) => {}
            // Un mailcore plus récent a migré le store : chaque synchronisation demandée d'ici serait
            // refusée. Rien ne reprendra sans redémarrage, donc les connexions sont rendues.
            Ok(_)
                if store
                    .require_current()
                    .is_err_and(|it| it.is_newer_schema()) =>
            {
                tracing::error!("{}", crate::UPDATED);
                break;
            }
            Ok(version) => match watchable(&store) {
                Ok(accounts) => {
                    unreadable = false;
                    let all_started = reconcile(&accounts, &mut held, &mut leaving, jobs, hold);
                    if seen.is_none() && held.is_empty() {
                        tracing::info!("aucun compte IMAP actif : aucune veille pour l'instant");
                    }
                    // Un fil que le système a refusé se redemande à la relecture suivante.
                    seen = all_started.then_some(version);
                }
                Err(source) => say_unreadable(&source, &mut unreadable),
            },
            Err(source) => say_unreadable(&source, &mut unreadable),
        }
        std::thread::park_timeout(every);
    }

    for watcher in held.values() {
        watcher.stop.store(true, Ordering::Relaxed);
    }
    for watcher in held.into_values() {
        drop(watcher.thread.join());
    }
    for thread in leaving {
        drop(thread.join());
    }
}

/// Dit **une fois** que les comptes ne se lisent plus. Les veilleurs en place continuent, et la
/// relecture suivante réessaie.
fn say_unreadable(source: &mailcore::Error, already: &mut bool) {
    if !std::mem::replace(already, true) {
        tracing::warn!(%source, "comptes illisibles : la veille garde ceux qu'elle connaît");
    }
}

/// Fait correspondre les veilleurs aux comptes voulus. Rend faux si un fil n'a pas pu naître.
fn reconcile(
    wanted: &[Account],
    held: &mut HashMap<i64, Held>,
    leaving: &mut Vec<JoinHandle<()>>,
    jobs: &Jobs,
    hold: &Arc<Hold>,
) -> bool {
    // **Le serveur entier, et rien d'autre** : un compte renommé garde sa connexion.
    let gone: Vec<i64> = held
        .iter()
        .filter(|(id, watcher)| {
            !wanted
                .iter()
                .any(|it| it.id.0 == **id && it.server.as_ref() == Some(&watcher.server))
        })
        .map(|(id, _)| *id)
        .collect();
    for id in &gone {
        if let Some(watcher) = held.remove(id) {
            watcher.stop.store(true, Ordering::Relaxed);
            leaving.push(watcher.thread);
        }
    }

    let mut started = 0_usize;
    let mut all = true;
    for account in wanted {
        let Some(server) = account.server.clone() else {
            continue;
        };
        if held.contains_key(&account.id.0) {
            continue;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_stop, thread_jobs) = (Arc::clone(&stop), jobs.clone());
        let (thread_hold, thread_account) = (Arc::clone(hold), account.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("mailcore-veille-{}", account.id.0))
            .spawn(move || thread_hold(&thread_account, &thread_jobs, &thread_stop));
        match spawned {
            Ok(thread) => {
                started += 1;
                held.insert(
                    account.id.0,
                    Held {
                        server,
                        stop,
                        thread,
                    },
                );
            }
            Err(source) => {
                all = false;
                tracing::error!(%source, "veilleur non démarré");
            }
        }
    }
    if started > 0 || !gone.is_empty() {
        tracing::info!(
            comptes = held.len(),
            nouveaux = started,
            quittes = gone.len(),
            "veille en cours"
        );
    }
    all
}

impl Drop for Watchers {
    /// Le drapeau est posé même si personne n'a appelé [`Watchers::stop`].
    ///
    /// Sans ça, un `Daemon` détruit laisserait ses veilleurs tourner sur un store qui n'est
    /// plus servi — et, en test, un fil par cas de test jusqu'à la fin du binaire.
    fn drop(&mut self) {
        self.halt();
    }
}

/// Les comptes qu'on peut surveiller.
fn watchable(store: &Store) -> mailcore::Result<Vec<Account>> {
    Ok(store
        .usable_accounts()?
        .into_iter()
        .filter(|it| it.kind == AccountKind::Imap && it.enabled && it.server.is_some())
        .collect())
}

/// La boucle d'un veilleur : connecter, attendre, déclencher, recommencer.
///
/// **Un compte refusé se dit.** Sans connexion il n'y a pas de synchronisation, donc pas de tâche, donc
/// rien à l'écran : le courrier n'arrivait plus en silence. Le premier refus en demande une, qui échoue
/// pour la même raison et la montre — une seule par série, un mot de passe refusé en boucle faisant
/// bloquer le compte.
fn watch(account: &Account, jobs: &Jobs, stop: &AtomicBool) {
    let mut told = false;
    keep_watching(
        account.id.0,
        stop,
        || {
            let ended = session(account, jobs, stop);
            if newly_refused(&ended, &mut told) {
                trigger(account.id.0, jobs);
            }
            ended
        },
        |wait| sleep_unless_stopped(wait, stop),
    );
}

/// Vrai au premier refus du mot de passe, de l'autorisation ou du certificat depuis la dernière session qui a tenu.
fn newly_refused(ended: &Ended, told: &mut bool) -> bool {
    if !ended.held.is_zero() {
        *told = false;
    }
    let refused = ended.outcome.as_ref().err().is_some_and(|source| {
        // Le mécanisme ne change que le nom du sort, pas le fait d'être refusé.
        let auth = AuthKind::Password;
        let fate = source
            .downcast_ref::<mailsync::Error>()
            .map(|it| crate::jobs::sync_fate(it, auth))
            .or_else(|| {
                let source = source.downcast_ref::<mailauth::Error>()?;
                Some(crate::jobs::secret_fate(source, auth))
            });
        // Sans `_` : un sort ajouté demain doit dire ici s'il arrête le courrier.
        match fate {
            Some(Fate::Password | Fate::Access | Fate::Missing | Fate::Insecure) => true,
            Some(Fate::Network | Fate::Other | Fate::Read) | None => false,
        }
    });
    refused && !std::mem::replace(told, true)
}

/// Comment une session s'est finie, et combien de temps elle avait écouté.
struct Ended {
    /// `Ok(())` **seulement** quand l'arrêt a été demandé.
    outcome: anyhow::Result<()>,
    /// Depuis l'authentification. Zéro si elle n'a pas eu lieu.
    held: Duration,
}

/// La règle de reconnexion, sans réseau ni horloge : `session` en tient une, `pause` attend et
/// rend faux si l'arrêt est demandé.
///
/// **Une panique ne tue pas le veilleur.** Elle emportait son fil sans que rien ne le montre, et le
/// compte n'était plus surveillé jusqu'au redémarrage. Elle vaut un refus immédiat : l'attente
/// croît jusqu'au plafond. Se reconnecter n'a pas d'effet chez le serveur — un veilleur n'écrit
/// rien —, et le courrier arrive encore par les synchronisations.
fn keep_watching(
    account: i64,
    stop: &AtomicBool,
    mut session: impl FnMut() -> Ended,
    mut pause: impl FnMut(Duration) -> bool,
) {
    let mut backoff = BACKOFF;
    while !stop.load(Ordering::Relaxed) {
        let ended = catch_unwind(AssertUnwindSafe(&mut session)).unwrap_or_else(|_| {
            // Ni le texte de la panique, ni sa charge : `maild::panics` a dit l'emplacement.
            Ended {
                outcome: Err(anyhow::anyhow!("panique pendant la veille")),
                held: Duration::ZERO,
            }
        });
        let Err(source) = ended.outcome else {
            // Sortie propre : l'arrêt est demandé. Rien à réessayer.
            return;
        };
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let wait = wait_after(backoff, ended.held);
        tracing::warn!(
            compte = account,
            source = %for_log(&source),
            attente = wait.as_secs(),
            "veille interrompue : reconnexion différée"
        );
        if !pause(wait) {
            return;
        }
        backoff = (wait * 2).min(BACKOFF_CAP);
    }
}

/// Ce que le journal dit d'une veille rompue : jamais le texte du serveur, qui cite une boîte ou un
/// compte — `docs/PRIVACY.md` §8.
fn for_log(source: &anyhow::Error) -> String {
    source
        .downcast_ref::<mailsync::Error>()
        .map_or_else(|| source.to_string(), mailsync::Error::for_log)
}

/// Combien attendre après une session interrompue. **Fonction pure.**
///
/// `backoff` est l'attente que les échecs précédents ont fait croître. Une session qui avait tenu
/// ([`HELD`]) la remet à zéro : sans ça, cinq coupures étalées sur des semaines suffisaient pour que
/// **chaque** reconnexion attende un quart d'heure, jusqu'au redémarrage. La durée et non « la
/// veille s'est mise en place » : un serveur qui accepte puis raccroche aussitôt recevrait une
/// connexion et une synchronisation toutes les trente secondes.
fn wait_after(backoff: Duration, held: Duration) -> Duration {
    if held >= HELD { BACKOFF } else { backoff }
}

/// Une session de veille : une connexion, tenue jusqu'à l'arrêt ou jusqu'à une panne.
///
/// Tout ce qui n'est pas l'arrêt est une erreur, donc une reconnexion après attente.
fn session(account: &Account, jobs: &Jobs, stop: &AtomicBool) -> Ended {
    let mut client = match sign_in(account) {
        Ok(client) => client,
        Err(source) => {
            return Ended {
                outcome: Err(source),
                held: Duration::ZERO,
            };
        }
    };
    let since = Instant::now();
    let outcome = watch_over(&mut client, account.id.0, jobs, stop, TICK);
    Ended {
        outcome,
        held: since.elapsed(),
    }
}

/// Ouvre la connexion d'un compte et s'authentifie.
fn sign_in(account: &Account) -> anyhow::Result<mailsync::Client<mailsync::tls::Encrypted>> {
    let server = account
        .server
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("compte sans serveur"))?;

    // Le secret est relu à **chaque** connexion, jamais mémorisé : c'est ce qui fait qu'un
    // jeton OAuth2 rafraîchi entre-temps est pris en compte sans redémarrer le démon, et qu'un
    // secret révoqué cesse de marcher.
    let secret =
        mailauth::session::secret_for(&server.host, &server.username, server.auth.as_str(), now())?;
    let mut client = mailsync::connect(server)?;
    match server.auth {
        AuthKind::Password => client.login(&server.username, &secret)?,
        AuthKind::OAuth2 => client.authenticate_xoauth2(&server.username, &secret)?,
    }
    Ok(client)
}

/// La veille sur une connexion **déjà authentifiée**.
///
/// ## Pourquoi la connexion est un paramètre
///
/// La même raison que pour `mailsync::sync_account_over` : c'est cette fonction que les tests
/// exercent contre `mailfake`, qui parle en clair. `mailsync::connect` refuse — à juste titre —
/// un serveur non chiffré, donc une fonction qui établirait elle-même la connexion serait
/// intestable. [`session`] est la couche au-dessus : elle chiffre, s'authentifie, puis appelle
/// celle-ci.
///
/// Sans cette séparation, la boucle qui décide **quand synchroniser** n'aurait aucune
/// couverture d'intégration — seules les fonctions pures autour en auraient, ce qui laisserait
/// le mécanisme lui-même non testé.
///
/// `tick` est la tranche d'attente, [`TICK`] en service : à cinq secondes, un test ne verrait jamais
/// ce qui se passe à la fin d'une tranche.
fn watch_over<S>(
    client: &mut mailsync::Client<S>,
    account: i64,
    jobs: &Jobs,
    stop: &AtomicBool,
    tick: Duration,
) -> anyhow::Result<()>
where
    S: std::io::Read + std::io::Write + mailsync::Timed,
{
    // La même raison qu'à la moisson : plusieurs serveurs n'annoncent `IDLE` qu'une fois
    // authentifiés, et s'en tenir au salut ferait croire qu'ils ne l'ont pas.
    client.refresh_capabilities_if_silent()?;
    let idle = client.has("IDLE");
    tracing::info!(compte = account, idle, "veille en place");

    // **Une connexion commence par rattraper.** `IDLE` n'annonce que ce qui arrive pendant
    // qu'on écoute : le courrier reçu application fermée, ou pendant une coupure, n'est annoncé
    // par personne. Sans cette ligne, il attendait l'échéance — vingt-quatre minutes — ou une
    // arrivée suivante ; le store du quotidien n'avait reçu que cinq messages en une semaine.
    // Une seule fois par connexion, jamais par tranche, et `trigger` ne double pas un job vivant.
    //
    // Sauf si l'arrêt est venu pendant la connexion : le compte vient peut-être d'être oublié.
    if stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    trigger(account, jobs);

    if !idle {
        // **La connexion est rendue.** Sans `IDLE` il n'y a rien à écouter, et la garder
        // ouverte pour ne jamais la lire prendrait une des quelques connexions simultanées que
        // le fournisseur accorde, pendant des heures, pour rien. L'échéance devient le seul
        // mécanisme — c'est-à-dire le comportement d'avant cette étape, qui reste correct.
        client.logout();
        loop {
            if !sleep_unless_stopped(REARM, stop) {
                return Ok(());
            }
            tracing::debug!(compte = account, "échéance sans IDLE : synchronisation");
            trigger(account, jobs);
        }
    }

    // `IDLE` ne surveille que la boîte courante. L'`INBOX` est la seule qui compte pour une
    // arrivée, et c'est le seul nom de boîte que la RFC 3501 §5.1 rend universel.
    client.examine(b"INBOX")?;

    loop {
        let armed_at = Instant::now();
        let tag = client.idle_start()?;
        let outcome = wait(client, stop, tick)?;
        // Les événements annoncés pendant la sortie comptent autant que celui qui nous a
        // réveillés : on sort d'abord, on décide ensuite.
        client.idle_done(&tag)?;

        // **Un plancher entre deux `IDLE`.** Un serveur qui annoncerait quelque chose à chaque
        // fois qu'on se met en attente — par bavardage, ou parce qu'il compte mal — ferait
        // tourner cette boucle aussi vite que le réseau le permet, et le fournisseur y verrait
        // un client qui le martèle. En régime normal l'annonce est rare et ce plancher ne coûte
        // rien : il ne s'applique que si le tour a duré moins d'une seconde.
        if let Some(left) = MIN_ARM.checked_sub(armed_at.elapsed())
            && !sleep_unless_stopped(left, stop)
        {
            return Ok(());
        }

        match outcome {
            Outcome::Stopped => return Ok(()),
            Outcome::Event => {
                tracing::info!(compte = account, "arrivée annoncée : synchronisation");
                trigger(account, jobs);
            }
            Outcome::Deadline => {
                // **L'échéance déclenche aussi.** Un événement d'`IDLE` peut être perdu — une
                // connexion coupée sans rien dire, un serveur qui n'annonce pas tout — et un
                // veilleur qui ne se fierait qu'aux événements laisserait alors le compte
                // périmé pour toujours. C'est la même raison qui rend `IDLE` du confort : le
                // mécanisme, c'est l'échéance.
                tracing::debug!(compte = account, "échéance : synchronisation");
                trigger(account, jobs);
            }
        }
    }
}

/// Ce qui a mis fin à une attente.
enum Outcome {
    /// Le serveur a annoncé quelque chose.
    Event,
    /// [`REARM`] est écoulé sans rien.
    Deadline,
    /// L'arrêt a été demandé.
    Stopped,
}

/// Attend un événement d'`IDLE`, par tranches, jusqu'à l'échéance.
///
/// La tranche est une **lecture bornée**, pas un sommeil : elle rend l'événement dès qu'il
/// arrive, et n'attend la fin de la tranche que s'il n'arrive rien. Le courrier ne subit donc
/// aucun retard dû au découpage — le découpage ne sert qu'à regarder le drapeau d'arrêt.
fn wait<S>(
    client: &mut mailsync::Client<S>,
    stop: &AtomicBool,
    tick: Duration,
) -> anyhow::Result<Outcome>
where
    S: std::io::Read + std::io::Write + mailsync::Timed,
{
    let deadline = Instant::now() + REARM;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return Ok(Outcome::Stopped);
        }
        if let Some(event) = client.idle_wait(tick)? {
            tracing::debug!(evenement = %event.text, "IDLE a parlé");
            return Ok(Outcome::Event);
        }
    }
    Ok(Outcome::Deadline)
}

/// Met une synchronisation du compte en file, sauf s'il y en a déjà une qui le couvre.
///
/// Appelée par un veilleur sur une annonce, et par le facteur après un envoi — la
/// synchronisation dépose la copie dans « Envoyés », `mailsync::sent`.
///
/// ## Pourquoi la garde existe
///
/// Un veilleur peut être réveillé plusieurs fois pendant qu'une synchronisation tourne — dix
/// messages qui arrivent d'affilée, c'est dix annonces. Sans garde, la file accumulerait dix
/// jobs qui feraient dix fois le même travail, dont neuf sur un store déjà à jour.
pub(crate) fn trigger(id: i64, jobs: &Jobs) {
    if covered(&jobs.list(), id) {
        tracing::debug!(compte = id, "synchronisation déjà en file");
        return;
    }
    match jobs.enqueue(Kind::Sync { account: Some(id) }) {
        Ok(job) => tracing::info!(compte = id, job, "synchronisation mise en file"),
        Err(source) => tracing::warn!(compte = id, %source, "synchronisation non mise en file"),
    }
}

/// Vrai si un job **en file** va synchroniser ce compte. **Fonction pure.**
///
/// **En file, et pas en cours** — depuis le 2026-10-20. Une synchronisation en cours a peut-être
/// déjà lu l'`INBOX` : l'annonce d'un message arrivé pendant qu'elle tourne était avalée, et le
/// message attendait la synchronisation suivante — l'échéance de vingt-quatre minutes, ou la
/// prochaine annonce. Une synchronisation en file, elle, n'a encore rien lu : elle verra le
/// message. Trouvé en relisant la conception du texte des PDF, qui avait la même question à se
/// poser pour l'index (`jobs::Jobs::follow`).
///
/// Séparée de [`trigger`] pour être testable : décider en même temps qu'on met en file
/// demanderait de faire tourner le fil de travail, donc de courser un job qui échoue vite — et
/// un test qui court après une course ne prouve rien de façon reproductible.
///
/// Un job `Sync { account: None }` couvre **tous** les comptes : c'est « synchronise tout », et
/// en ajouter un pour un compte particulier ferait refaire ce qu'il va faire de toute façon.
pub(crate) fn covered(pending: &[crate::jobs::Snapshot], account: i64) -> bool {
    pending.iter().any(|it| {
        it.state == crate::jobs::State::Queued
            && matches!(it.kind, Kind::Sync { account: only } if only.is_none_or(|it| it == account))
    })
}

/// Vrai si une synchronisation de ce compte est en file **ou en cours**. Pour qui attend la fin de celle
/// qui tourne, et non ce qui arrive après elle.
pub(crate) fn under_way(jobs: &[crate::jobs::Snapshot], account: i64) -> bool {
    covered(jobs, account)
        || jobs.iter().any(|it| {
            it.state == crate::jobs::State::Running
                && matches!(it.kind, Kind::Sync { account: only } if only.is_none_or(|it| it == account))
        })
}

/// Dort, en se réveillant assez souvent pour voir un arrêt. Rend faux si l'arrêt est demandé.
fn sleep_unless_stopped(total: Duration, stop: &AtomicBool) -> bool {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(left.min(TICK));
    }
    !stop.load(Ordering::Relaxed)
}

/// L'horloge, en secondes Unix.
fn now() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |it| it.as_secs()),
    )
    .unwrap_or(i64::MAX)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{
        BACKOFF, BACKOFF_CAP, Ended, HELD, covered, keep_watching, newly_refused,
        sleep_unless_stopped, under_way, wait_after,
    };
    use crate::jobs::{Kind, Snapshot, State};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    #[test]
    fn the_journal_of_a_broken_watch_does_not_quote_the_server() {
        let refused = anyhow::Error::from(mailsync::Error::Refused {
            command: "SELECT".to_owned(),
            reason: "[NONEXISTENT] Mailbox doesn't exist: Dossier-Secret".to_owned(),
        });
        let said = super::for_log(&refused);
        assert!(!said.contains("Secret"), "{said}");
        assert!(
            said.contains("SELECT") && said.contains("NONEXISTENT"),
            "{said}"
        );
        // Ce qui ne vient pas du serveur se lit en entier.
        assert_eq!(super::for_log(&anyhow::anyhow!("panique")), "panique");
    }
    fn job(kind: Kind, state: State) -> Snapshot {
        Snapshot {
            id: 1,
            kind,
            state,
            done: 0,
            total: 0,
            message: None,
            queued_at: 0,
            finished_at: None,
            filter: None,
            accounts: Vec::new(),
        }
    }

    #[test]
    fn nothing_pending_means_nothing_covers() {
        assert!(!covered(&[], 4));
    }

    #[test]
    fn a_queued_sync_of_this_account_covers_it() {
        let pending = [job(Kind::Sync { account: Some(4) }, State::Queued)];
        assert!(covered(&pending, 4));
    }

    /// Le défaut corrigé le 2026-10-20 : une synchronisation **en cours** a peut-être déjà lu
    /// l'`INBOX`, et l'annonce d'un message arrivé pendant ne doit pas être avalée.
    #[test]
    fn a_running_sync_does_not_cover_what_arrives_while_it_runs() {
        for kind in [
            Kind::Sync { account: Some(4) },
            Kind::Sync { account: None },
        ] {
            let pending = [job(kind, State::Running)];
            assert!(!covered(&pending, 4), "{kind:?}");
        }
    }

    #[test]
    fn a_running_sync_is_enough_for_who_waits_for_its_end() {
        for account in [Some(4), None] {
            for state in [State::Queued, State::Running] {
                assert!(under_way(&[job(Kind::Sync { account }, state)], 4));
            }
            // Finie ou ratée, il en faut une autre.
            for state in [State::Done, State::Failed, State::Cancelled] {
                assert!(!under_way(&[job(Kind::Sync { account }, state)], 4));
            }
        }
        let other = Kind::Sync { account: Some(2) };
        assert!(!under_way(&[job(other, State::Running)], 4));
        assert!(!under_way(&[], 4));
    }

    #[test]
    fn a_sync_of_every_account_covers_this_one_too() {
        // « Synchronise tout » va passer sur ce compte : en ajouter un ferait le travail deux
        // fois, dont une sur un store déjà à jour.
        let pending = [job(Kind::Sync { account: None }, State::Queued)];
        assert!(covered(&pending, 4));
    }

    #[test]
    fn a_sync_of_another_account_does_not_cover_this_one() {
        let pending = [job(Kind::Sync { account: Some(2) }, State::Queued)];
        assert!(!covered(&pending, 4));
    }

    #[test]
    fn a_finished_sync_covers_nothing() {
        // Le cas qui compte : sans le test sur l'état, un compte cesserait d'être synchronisé
        // dès sa première synchronisation réussie — et le veilleur ne servirait plus à rien.
        for state in [State::Done, State::Cancelled, State::Failed] {
            let pending = [job(Kind::Sync { account: Some(4) }, state)];
            assert!(!covered(&pending, 4), "{state:?} ne doit pas couvrir");
        }
    }

    #[test]
    fn a_job_of_another_kind_covers_nothing() {
        let pending = [
            job(Kind::Index, State::Running),
            job(Kind::Thread, State::Queued),
        ];
        assert!(!covered(&pending, 4));
    }

    #[test]
    fn a_refused_account_is_told_once_until_it_works_again() {
        let ended = |source: anyhow::Error, held| Ended {
            outcome: Err(source),
            held,
        };
        let refused = || {
            let reason = "[AUTHENTICATIONFAILED] non".to_owned();
            ended(
                mailsync::Error::AuthRefused { reason }.into(),
                Duration::ZERO,
            )
        };
        let cut = |held| {
            let source = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            ended(mailsync::Error::Network(source).into(), held)
        };
        let mut told = false;
        // Une coupure n'est pas un refus : sa reconnexion synchronisera.
        assert!(!newly_refused(&cut(Duration::ZERO), &mut told));
        assert!(newly_refused(&refused(), &mut told));
        assert!(!newly_refused(&refused(), &mut told), "à chaque essai");
        assert!(!newly_refused(&cut(Duration::ZERO), &mut told));
        assert!(!newly_refused(&refused(), &mut told), "il n'a pas remarché");
        // Il a remarché, puis le mot de passe a changé.
        assert!(!newly_refused(&cut(Duration::from_secs(60)), &mut told));
        assert!(newly_refused(&refused(), &mut told));
        // Un accès retiré compte aussi.
        let missing = ended(mailauth::Error::Empty.into(), Duration::ZERO);
        assert!(newly_refused(&missing, &mut false));
        let stranger = Ended {
            outcome: Err(mailsync::Error::Tls {
                reason: String::new(),
            }
            .into()),
            held: Duration::ZERO,
        };
        assert!(newly_refused(&stranger, &mut false));
    }

    /// Les attentes d'un veilleur dont chaque session finit en erreur, après avoir tenu `held`.
    fn waits(mut held: impl FnMut(usize) -> Duration, sessions: usize) -> Vec<Duration> {
        let mut said = Vec::new();
        let mut turn = 0;
        keep_watching(
            1,
            &AtomicBool::new(false),
            || {
                turn += 1;
                Ended {
                    outcome: Err(anyhow::anyhow!("coupure")),
                    held: held(turn),
                }
            },
            |wait| {
                said.push(wait);
                said.len() < sessions
            },
        );
        said
    }

    #[test]
    fn a_session_that_held_starts_the_wait_over() {
        // Un portable mis en veille chaque soir : dix coupures après une heure d'écoute. L'attente
        // ne redescendait jamais, et la sixième reconnexion attendait déjà un quart d'heure.
        assert_eq!(waits(|_| Duration::from_secs(3_600), 10), vec![BACKOFF; 10]);
        // Et une panne de fournisseur s'oublie une fois passée : cinq refus, puis une heure tenue.
        let after_outage = waits(
            |turn| {
                if turn == 6 {
                    Duration::from_secs(3_600)
                } else {
                    Duration::ZERO
                }
            },
            7,
        );
        assert_eq!(after_outage[4], Duration::from_secs(480));
        assert_eq!(after_outage[5], BACKOFF);
        assert_eq!(after_outage[6], BACKOFF * 2);
    }

    #[test]
    fn a_server_that_refuses_is_never_hammered() {
        // Le contrôle inverse : remettre l'attente à zéro à chaque connexion ferait passer le test
        // d'au-dessus, et bloquer le compte chez le fournisseur.
        let refused = waits(|_| Duration::ZERO, 10);
        assert_eq!(
            refused[..5],
            [30, 60, 120, 240, 480].map(Duration::from_secs)
        );
        assert!(refused[5..].iter().all(|it| *it == BACKOFF_CAP));
        // Une session qui raccroche aussitôt mise en place n'a pas tenu non plus.
        let just_short = HELD.saturating_sub(Duration::from_millis(1));
        assert_eq!(waits(|_| just_short, 6)[5], BACKOFF_CAP);
        assert_eq!(wait_after(BACKOFF_CAP, HELD), BACKOFF);
    }

    #[test]
    fn a_panic_during_a_session_does_not_end_the_watch_and_does_not_loop() {
        // Une dépendance qui panique emportait le fil : plus aucune annonce, et rien ne le disait.
        let mut sessions = 0;
        let mut said = Vec::new();
        keep_watching(
            1,
            &AtomicBool::new(false),
            || {
                sessions += 1;
                assert!(sessions > 7, "panique voulue par le test");
                Ended {
                    outcome: Ok(()),
                    held: Duration::ZERO,
                }
            },
            |wait| {
                said.push(wait);
                true
            },
        );
        assert_eq!(sessions, 8, "le veilleur n'a pas repris après ses paniques");
        // Chaque reprise attend plus que la précédente, jusqu'au plafond : pas de boucle serrée.
        assert_eq!(said[0], BACKOFF);
        assert!(said.windows(2).all(|it| it[0] <= it[1]), "{said:?}");
        assert_eq!(said[6], BACKOFF_CAP);
    }

    #[test]
    fn a_sleep_gives_up_as_soon_as_the_stop_flag_is_set() {
        // La borne d'arrêt d'un veilleur. Sans elle, arrêter le démon attendrait l'échéance.
        let stop = AtomicBool::new(true);
        let started = Instant::now();
        assert!(!sleep_unless_stopped(Duration::from_secs(900), &stop));
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "l'arrêt n'a pas été vu tout de suite"
        );
    }

    #[test]
    fn a_sleep_that_is_not_stopped_waits_and_says_so() {
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        assert!(sleep_unless_stopped(Duration::from_millis(80), &stop));
        assert!(started.elapsed() >= Duration::from_millis(80));
        assert!(!stop.load(Ordering::Relaxed));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod loop_tests {
    //! La boucle de veille, **contre un vrai serveur et un vrai registre de jobs**.
    //!
    //! Ce que les tests des fonctions pures ne disent pas : est-ce qu'une arrivée annoncée
    //! finit par mettre une synchronisation en file ? C'est le mécanisme entier du module, et
    //! c'était la seule partie sans couverture.

    use super::{Jobs, Kind, watch_over};
    use crate::jobs::Sources;
    use mailcore::Mailbox;
    use mailfake::{Config, Fault, Server};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Bien sous l'échéance, bien au-dessus d'une tranche : un veilleur sorti avant ne l'attendait pas,
    /// si chargée que soit la machine. Que la tranche soit courte se lit sur sa constante.
    const STOPPED: Duration = Duration::from_secs(300);
    const _: () = assert!(super::TICK.as_secs() <= 5 && super::REARM.as_secs() > 900);

    /// Un registre de jobs sur un store vide et jetable.
    fn jobs() -> (tempfile::TempDir, Jobs) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        (dir, Jobs::start(mailbox, root, Sources::default()))
    }

    /// Un client connecté, authentifié, avec un délai de lecture large.
    ///
    /// Il ne borne que les échanges ordinaires : `idle_wait` pose la tranche à sa place le temps de
    /// l'attente. À 200 ms, le salut même du serveur le dépassait sur une machine chargée.
    fn connect(server: &Server) -> mailsync::Client<TcpStream> {
        let stream = TcpStream::connect(server.address()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut client = mailsync::Client::greet(stream).unwrap();
        client.login("marie@exemple.fr", "secret").unwrap();
        client
    }

    /// Combien de synchronisations le registre a vu passer, finies comprises.
    fn syncs(jobs: &Jobs) -> usize {
        jobs.list()
            .iter()
            .filter(|it| matches!(it.kind, Kind::Sync { .. }))
            .count()
    }

    /// Attend qu'il y ait eu au moins `wanted` synchronisations, ou rend faux au bout de
    /// `patience`.
    ///
    /// Sonde le registre plutôt que d'attendre une durée fixe : le veilleur passe par un
    /// aller-retour réseau et par un `EXAMINE` avant de pouvoir annoncer quoi que ce soit, et
    /// une attente fixe serait soit trop courte sur une machine lente, soit du temps perdu.
    fn wait_for_syncs(jobs: &Jobs, wanted: usize, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        while Instant::now() < deadline {
            if syncs(jobs) >= wanted {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn a_connection_catches_up_before_it_listens() {
        // Le courrier reçu application fermée : personne ne l'annonce, et il attendait
        // l'échéance, vingt-quatre minutes. Un serveur muet doit donc recevoir une
        // synchronisation dès la connexion — et une seule, voir `a_quiet_server_…`.
        let server =
            Server::start(Config::with_inbox().with_fault(Fault::IdleStaysSilent)).unwrap();
        let (_dir, jobs) = jobs();
        let mut client = connect(&server);
        let stop = Arc::new(AtomicBool::new(false));

        let watcher_stop = Arc::clone(&stop);
        let watcher_jobs = jobs.clone();
        let watcher = std::thread::spawn(move || {
            watch_over(&mut client, 7, &watcher_jobs, &watcher_stop, super::TICK)
        });

        let caught_up = wait_for_syncs(&jobs, 1, Duration::from_secs(300));
        stop.store(true, Ordering::Relaxed);
        drop(watcher.join());

        assert!(caught_up, "aucune synchronisation à la connexion");
        assert!(
            jobs.list()
                .iter()
                .any(|it| matches!(it.kind, Kind::Sync { account: Some(7) })),
            "le rattrapage ne vise pas le compte du veilleur : {:?}",
            jobs.list()
        );
    }

    #[test]
    fn an_announced_arrival_queues_a_synchronisation() {
        // **Le test qui compte.** C'est la raison d'être du module : le serveur dit qu'il s'est
        // passé quelque chose, et une synchronisation part. Elle vient **après** celle de la
        // connexion : en attendre une seule ne prouverait plus rien, le rattrapage la donne.
        let server = Server::start(Config::with_inbox().announcing_on_idle("* 4 EXISTS")).unwrap();
        let (_dir, jobs) = jobs();
        let mut client = connect(&server);
        let stop = Arc::new(AtomicBool::new(false));

        let watcher_stop = Arc::clone(&stop);
        let watcher_jobs = jobs.clone();
        let watcher = std::thread::spawn(move || {
            watch_over(&mut client, 7, &watcher_jobs, &watcher_stop, super::TICK)
        });

        assert!(
            wait_for_syncs(&jobs, 2, Duration::from_secs(300)),
            "aucune synchronisation mise en file après une arrivée annoncée"
        );
        stop.store(true, Ordering::Relaxed);
        drop(watcher.join());

        let queued = jobs.list();
        assert!(
            queued
                .iter()
                .any(|it| matches!(it.kind, Kind::Sync { account: Some(7) })),
            "la synchronisation ne vise pas le compte du veilleur : {queued:?}"
        );
    }

    #[test]
    fn a_quiet_server_queues_nothing() {
        // L'autre moitié : un serveur qui se tait ne doit rien déclencher **de plus** que le
        // rattrapage de la connexion avant l'échéance, qui est à vingt-quatre minutes. Un
        // veilleur qui synchroniserait par acquit de conscience à chaque tranche de cinq
        // secondes serait pire que pas de veilleur du tout.
        let server =
            Server::start(Config::with_inbox().with_fault(Fault::IdleStaysSilent)).unwrap();
        let (_dir, jobs) = jobs();
        let mut client = connect(&server);
        let stop = Arc::new(AtomicBool::new(false));

        let watcher_stop = Arc::clone(&stop);
        let watcher_jobs = jobs.clone();
        let watcher = std::thread::spawn(move || {
            watch_over(
                &mut client,
                7,
                &watcher_jobs,
                &watcher_stop,
                Duration::from_millis(50),
            )
        });

        assert!(
            !wait_for_syncs(&jobs, 2, Duration::from_secs(2)),
            "une synchronisation a été mise en file alors que le serveur n'a rien dit : {:?}",
            jobs.list()
        );
        stop.store(true, Ordering::Relaxed);
        drop(watcher.join());
    }

    #[test]
    fn a_watcher_stops_when_it_is_asked_to() {
        // La borne d'arrêt du démon, mesurée : le fil doit sortir en une tranche, pas attendre
        // la prochaine arrivée — qui peut ne jamais venir.
        let server =
            Server::start(Config::with_inbox().with_fault(Fault::IdleStaysSilent)).unwrap();
        let (_dir, jobs) = jobs();
        let mut client = connect(&server);
        let stop = Arc::new(AtomicBool::new(false));

        let watcher_stop = Arc::clone(&stop);
        let watcher = std::thread::spawn(move || {
            watch_over(&mut client, 7, &jobs, &watcher_stop, super::TICK)
        });

        std::thread::sleep(Duration::from_millis(300));
        let asked = Instant::now();
        stop.store(true, Ordering::Relaxed);
        let outcome = watcher.join();

        assert!(
            asked.elapsed() < STOPPED,
            "l'arrêt a demandé {:?} : le veilleur attend l'échéance",
            asked.elapsed()
        );
        assert!(
            matches!(outcome, Ok(Ok(()))),
            "un arrêt demandé est une sortie normale, pas une erreur : {outcome:?}"
        );
    }

    #[test]
    fn a_server_without_idle_queues_nothing_before_the_deadline() {
        // Sans `IDLE`, le veilleur rattrape, rend sa connexion et attend l'échéance. Rien d'autre
        // ne doit partir avant — et surtout, il doit rester arrêtable pendant cette attente.
        let server = Server::start(Config::with_inbox().without_idle()).unwrap();
        let (_dir, jobs) = jobs();
        let mut client = connect(&server);
        let stop = Arc::new(AtomicBool::new(false));

        let watcher_stop = Arc::clone(&stop);
        let watcher_jobs = jobs.clone();
        let watcher = std::thread::spawn(move || {
            watch_over(&mut client, 7, &watcher_jobs, &watcher_stop, super::TICK)
        });

        assert!(
            wait_for_syncs(&jobs, 1, Duration::from_secs(300)),
            "le chemin sans IDLE ne rattrape pas à la connexion"
        );
        assert!(
            !wait_for_syncs(&jobs, 2, Duration::from_millis(600)),
            "une synchronisation est partie avant l'échéance : {:?}",
            jobs.list()
        );
        let asked = Instant::now();
        stop.store(true, Ordering::Relaxed);
        drop(watcher.join());
        assert!(
            asked.elapsed() < STOPPED,
            "le chemin sans IDLE n'est pas arrêtable avant l'échéance : {:?}",
            asked.elapsed()
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod account_tests {
    //! Les comptes changent pendant que l'application tourne.

    use super::{Hold, Jobs, Watchers, watch_over};
    use crate::jobs::Sources;
    use mailcore::{AccountId, AuthKind, Mailbox, Security, Store};
    use mailfake::{Config, Fault, Server};
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Ce que les veilleurs ont fait, dans l'ordre : `+hôte` à l'ouverture, `-hôte` une fois la
    /// connexion rendue.
    type Seen = Arc<Mutex<Vec<String>>>;

    /// Un veilleur qui tient une **vraie** connexion à `mailfake`, en clair : seuls TLS et le
    /// trousseau sont remplacés.
    fn holding(server: &Server, seen: &Seen) -> Arc<Hold> {
        let (address, seen) = (server.address(), Arc::clone(seen));
        Arc::new(move |account, jobs, stop| {
            let host = account.server.as_ref().unwrap().host.clone();
            let stream = TcpStream::connect(address).unwrap();
            let mut client = mailsync::Client::greet(stream).unwrap();
            client.login("marie@exemple.fr", "secret").unwrap();
            seen.lock().unwrap().push(format!("+{host}"));
            let outcome = watch_over(&mut client, account.id.0, jobs, stop, super::TICK);
            drop(client);
            assert!(outcome.is_ok(), "{outcome:?}");
            seen.lock().unwrap().push(format!("-{host}"));
        })
    }

    fn account(store: &Store, name: &str, host: &str) -> AccountId {
        let writer = store.writer().unwrap();
        let id = writer
            .upsert_imap_account(
                name,
                &mailcore::Server {
                    host: host.to_owned(),
                    port: 993,
                    username: name.to_owned(),
                    auth: AuthKind::Password,
                    security: Security::Tls,
                },
            )
            .unwrap();
        writer.commit().unwrap();
        id
    }

    fn enable(store: &Store, id: AccountId, enabled: bool) {
        let writer = store.writer().unwrap();
        writer.set_account_enabled(id, enabled).unwrap();
        writer.commit().unwrap();
    }

    /// Attend que `seen` vaille `wanted` ; la borne n'est là que pour un test qui échoue.
    fn reaches(seen: &Seen, wanted: &[&str]) {
        let deadline = Instant::now() + Duration::from_secs(300);
        loop {
            let now = seen.lock().unwrap().clone();
            if now == wanted {
                return;
            }
            assert!(Instant::now() < deadline, "{now:?} au lieu de {wanted:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn accounts_added_changed_and_forgotten_are_followed_without_a_restart() {
        let server =
            Server::start(Config::with_inbox().with_fault(Fault::IdleStaysSilent)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start(mailbox, root.clone(), Sources::default());
        let store = Store::open(&root).unwrap();
        let seen: Seen = Arc::default();

        // **La première utilisation** : aucun compte. Le superviseur sortait ici, pour toujours.
        let watchers = Watchers::start_with(
            &root,
            jobs,
            Duration::from_millis(20),
            holding(&server, &seen),
        );
        std::thread::sleep(Duration::from_millis(200));
        reaches(&seen, &[]);

        let marie = account(&store, "marie@exemple.fr", "un.invalid");
        reaches(&seen, &["+un.invalid"]);

        // Une écriture qui ne touche pas au compte — le nom affiché, un autre compte en pause — ne
        // coupe pas sa connexion.
        let paul = account(&store, "paul@exemple.fr", "deux.invalid");
        reaches(&seen, &["+un.invalid", "+deux.invalid"]);

        // « Oublier… » met en pause : la connexion authentifiée restait ouverte.
        enable(&store, paul, false);
        reaches(&seen, &["+un.invalid", "+deux.invalid", "-deux.invalid"]);

        // Un compte réactivé est repris ; celui qu'on n'a pas touché n'a pas bougé.
        enable(&store, paul, true);
        reaches(
            &seen,
            &[
                "+un.invalid",
                "+deux.invalid",
                "-deux.invalid",
                "+deux.invalid",
            ],
        );
        assert!(
            store
                .usable_accounts()
                .unwrap()
                .iter()
                .any(|it| it.id == marie)
        );

        // L'arrêt prévient tout le monde, y compris ceux arrivés après le démarrage.
        watchers.stop();
        let mut last = seen.lock().unwrap()[4..].to_vec();
        last.sort();
        assert_eq!(last, ["-deux.invalid", "-un.invalid"]);
    }

    #[test]
    fn a_corrected_server_is_watched_and_the_old_one_is_left() {
        let account = |host: &str| mailcore::Account {
            server: Some(mailcore::Server {
                host: host.to_owned(),
                port: 993,
                username: "marie@exemple.fr".to_owned(),
                auth: AuthKind::Password,
                security: Security::Tls,
            }),
            ..template()
        };
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start(mailbox, root, Sources::default());
        let hold: Arc<Hold> = Arc::new(|_, _, stop| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let (mut held, mut leaving) = (std::collections::HashMap::new(), Vec::new());

        assert!(super::reconcile(
            &[account("ancien.invalid")],
            &mut held,
            &mut leaving,
            &jobs,
            &hold
        ));
        let first = Arc::clone(&held[&1].stop);

        // Renommé : la même connexion.
        let mut renamed = account("ancien.invalid");
        renamed.display_name = "Perso".to_owned();
        super::reconcile(&[renamed], &mut held, &mut leaving, &jobs, &hold);
        assert!(Arc::ptr_eq(&first, &held[&1].stop));
        assert!(leaving.is_empty());

        super::reconcile(
            &[account("nouveau.invalid")],
            &mut held,
            &mut leaving,
            &jobs,
            &hold,
        );
        assert!(first.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(leaving.len(), 1);
        assert_eq!(held[&1].server.host, "nouveau.invalid");

        super::reconcile(&[], &mut held, &mut leaving, &jobs, &hold);
        assert!(held.is_empty());
        for thread in leaving {
            thread.join().unwrap();
        }
    }

    /// Un compte quelconque, numéro 1.
    fn template() -> mailcore::Account {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        account(&store, "marie@exemple.fr", "x.invalid");
        store.usable_accounts().unwrap().remove(0)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod courtesy_tests {
    //! La régression du 2026-09-09, vue depuis le veilleur.

    use super::super::watch::watch_over;
    use crate::jobs::{Jobs, Kind, Sources};
    use mailcore::Mailbox;
    use mailfake::{Config, Server};
    use std::net::TcpStream;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn a_courtesy_line_does_not_queue_a_synchronisation() {
        // Le serveur dit `* OK Still here` dès la mise en attente, et rien d'autre. Le veilleur
        // ne doit rien déclencher **de plus** que le rattrapage de la connexion : c'est de la
        // politesse, pas du courrier. Le serveur la répète à chaque `IDLE`, donc une ligne prise
        // pour une arrivée donnerait une synchronisation par seconde — deux au moins ici.
        let server =
            Server::start(Config::with_inbox().announcing_on_idle("* OK Still here")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let mailbox = Arc::new(Mutex::new(Mailbox::open(&root).unwrap()));
        let jobs = Jobs::start(mailbox, root, Sources::default());

        let stream = TcpStream::connect(server.address()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(120)))
            .unwrap();
        let mut client = mailsync::Client::greet(stream).unwrap();
        client.login("marie@exemple.fr", "secret").unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let watcher_stop = Arc::clone(&stop);
        let watcher_jobs = jobs.clone();
        let watcher = std::thread::spawn(move || {
            watch_over(&mut client, 7, &watcher_jobs, &watcher_stop, super::TICK)
        });

        std::thread::sleep(Duration::from_secs(2));
        let queued = jobs.list();
        stop.store(true, Ordering::Relaxed);
        drop(watcher.join());

        let syncs = queued
            .iter()
            .filter(|it| matches!(it.kind, Kind::Sync { .. }))
            .count();
        assert!(
            syncs <= 1,
            "une ligne de courtoisie a déclenché une synchronisation : {queued:?}"
        );
    }
}
