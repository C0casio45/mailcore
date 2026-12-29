//! Le facteur : la boucle qui vide la file d'envoi, en fond.
//!
//! ## Pourquoi une boucle et pas un envoi synchrone
//!
//! La règle 3 du `CLAUDE.md` : l'interface ne bloque jamais sur le réseau. Un clic sur
//! « envoyer » écrit une ligne dans la file et rend la main ; c'est ce fil-ci qui parle au
//! serveur. Une poignée de main TLS, une authentification et un transfert de 25 Mo sur une
//! liaison montante ordinaire, c'est de l'ordre de la minute — une interface qui attend ça est
//! une interface figée.
//!
//! Le corollaire compte autant : un message est **en file avant d'être parti**, donc il survit
//! à la fermeture de la fenêtre, à l'arrêt du démon et à une coupure de courant. C'est ce que le
//! critère 2 de `docs/PHASE-3.md` demande, et ce fil n'en est que le moteur — la garantie est
//! dans `mailsmtp::queue`.
//!
//! ## Ce que ce fil ne décide pas
//!
//! Ni le doute, ni le recul, ni l'abandon. Tout ça est dans `mailsmtp::queue::deliver_one`, qui
//! est aussi ce qu'appelle `mail send`. Deux moteurs, une seule règle — et c'est délibéré : une
//! deuxième copie de la décision finirait par diverger, et la divergence s'appelle ici un
//! doublon chez le destinataire.
//!
//! ## Le réveil
//!
//! Le fil dort sur une variable de condition, pas sur un délai. [`Postman::nudge`] le réveille
//! quand un client vient de mettre un message en file ; sans elle, un envoi attendrait le tic
//! suivant, et une interface qui met cinq secondes à partir donne l'impression de n'avoir rien
//! fait. Un message **retenu** — les dix secondes de rétractation, un recul après un refus —
//! réveille le fil à son heure ([`Store::next_due`]) : le `nudge` d'`outbox.send` arrive
//! pendant la rétractation, trouve une file sans rien de remettable, et sans cette heure le
//! fil se rendormait trente secondes. Le tic reste, comme filet : il rattrape ceux qu'un autre
//! processus — `mail send` — a mis en file sans pouvoir nous prévenir.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use camino::{Utf8Path, Utf8PathBuf};
use mailcore::{Account, AccountId, OutboxId, Outgoing, SendState, Store};
use mailsmtp::client::Credential;
use mailsmtp::queue::{Outcome, deliver_one_until};
use mailsmtp::submit::Submitter;

/// Le filet : à quelle fréquence regarder la file sans avoir été réveillé.
///
/// Trente secondes. Assez court pour qu'un message reporté par le recul minimal — une minute —
/// ne traîne pas, assez long pour qu'un démon au repos ne relise pas la file cent fois par
/// minute pour rien. Le cas normal ne l'utilise pas : [`Postman::nudge`] réveille tout de suite,
/// et une ligne retenue réveille à son heure — voir [`pause`].
const TICK: Duration = Duration::from_secs(30);

/// De combien se réveiller **après** l'heure d'une ligne retenue.
///
/// [`Store::deliverable`] compare des secondes entières : une ligne due à `t` est remettable
/// dès que l'horloge marque `t`, à la milliseconde zéro. Se réveiller pile dessus risquerait
/// de lire encore `t - 1` ; vingt millisecondes de plus suffisent, une seconde de plus serait
/// une seconde de retard sur chaque envoi.
const AFTER_DUE: Duration = Duration::from_millis(20);

/// Combien de messages remettre par passage.
///
/// Dix, et la borne n'est pas là pour la mémoire : elle est là pour qu'un arrêt du démon
/// n'attende pas la remise de cent messages. Entre deux lots, le drapeau d'arrêt est relu.
const BATCH: u32 = 10;

/// Ce qui remet un message et dit s'il est parti : [`deliver`], ou un essai.
pub(crate) type Remit = dyn Fn(&Store, &[Account], &Outgoing, i64, &AtomicBool) -> bool + Send;

/// Le fil qui vide la file d'envoi.
pub struct Postman {
    stop: Arc<AtomicBool>,
    /// Ce sur quoi le fil dort. Le booléen est le réveil demandé.
    wake: Arc<(Mutex<bool>, Condvar)>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Postman {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Postman")
            .field("en_vie", &self.handle.lock().is_ok_and(|it| it.is_some()))
            .finish()
    }
}

impl Postman {
    /// Démarre le facteur.
    ///
    /// **N'ouvre pas le store sur le chemin appelant**, pour la même raison que
    /// `watch::Watchers::start` : le démon démarre derrière la première image de la coquille, et
    /// le critère 1 de la phase 2 se mesure là.
    ///
    /// `on_sent` est appelée une fois par compte dont au moins un message vient de partir, après
    /// le passage : c'est ce qui met en file la synchronisation qui dépose la copie dans
    /// « Envoyés » — `mailsync::sent`. Le facteur parle SMTP ; la copie est l'affaire d'une
    /// session IMAP, donc d'un job, jamais de ce fil.
    #[must_use]
    pub fn start(store: &Utf8Path, on_sent: impl Fn(AccountId) + Send + 'static) -> Self {
        Self::start_with(store, on_sent, Box::new(deliver), TICK)
    }

    /// [`Self::start`], avec ce qui remet un message.
    ///
    /// [`deliver`] exige TLS et un secret du trousseau : sans cette couture, ni l'arrêt pendant un
    /// transfert ni la reprise après une panique n'auraient de test. `tick` en est une autre : un
    /// test le met hors d'atteinte pour qu'un réveil à l'heure ne se confonde pas avec un tic.
    pub(crate) fn start_with(
        store: &Utf8Path,
        on_sent: impl Fn(AccountId) + Send + 'static,
        remit: Box<Remit>,
        tick: Duration,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let root: Utf8PathBuf = store.to_owned();
        let thread_stop = Arc::clone(&stop);
        let thread_wake = Arc::clone(&wake);

        let started = std::thread::Builder::new()
            .name("mailcore-facteur".to_owned())
            .spawn(move || run(&root, &thread_stop, &thread_wake, &on_sent, &*remit, tick));
        let handle = match started {
            Ok(handle) => Some(handle),
            // Ne pas pouvoir créer un fil est une panne du système. La file reste remettable à
            // la main par `mail send --flush` : rien n'est perdu, seulement différé.
            Err(source) => {
                tracing::error!(%source, "facteur non démarré : la file ne partira pas seule");
                None
            }
        };
        Self {
            stop,
            wake,
            handle: Mutex::new(handle),
        }
    }

    /// Réveille le facteur tout de suite.
    ///
    /// Appelée par `outbox.send` juste après avoir mis un message en file. Sans effet si le fil
    /// n'a pas démarré, et sans effet néfaste si le fil est déjà en train de travailler : le
    /// booléen reste posé et le passage suivant le consomme.
    pub fn nudge(&self) {
        let (posted, condvar) = &*self.wake;
        if let Ok(mut posted) = posted.lock() {
            *posted = true;
        }
        condvar.notify_all();
    }

    /// Demande l'arrêt et attend le fil.
    ///
    /// **Peut attendre la fin d'une remise en cours**, et c'est voulu : couper au milieu d'un
    /// transfert laisserait un message douteux pour rien. Le pire cas est le délai de lecture
    /// SMTP, cinq minutes, sur un serveur qui ne répond plus après le point final.
    ///
    /// Par `&self` : le facteur est partagé avec l'API. Appelé deux fois, le second appel n'attend
    /// rien.
    pub fn stop(&self) {
        self.halt();
        let handle = self.handle.lock().ok().and_then(|mut it| it.take());
        if let Some(handle) = handle {
            // Un facteur qui a paniqué ne doit pas empêcher le démon de s'arrêter.
            drop(handle.join());
        }
        tracing::info!("facteur arrêté");
    }

    /// Demande l'arrêt sans attendre : aucun message de plus ne part après celui en cours.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.nudge();
    }
}

impl Drop for Postman {
    /// Le drapeau est posé même si personne n'a appelé [`Postman::stop`].
    fn drop(&mut self) {
        self.halt();
    }
}

/// La boucle : dormir, regarder la file, remettre, recommencer.
fn run(
    root: &Utf8Path,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    on_sent: &dyn Fn(AccountId),
    remit: &Remit,
    tick: Duration,
) {
    // Le store est ouvert **une fois**, dans ce fil. Le réouvrir à chaque passage coûterait une
    // migration de schéma vérifiée trente fois par minute.
    //
    // **Et redemandé tant qu'il ne s'ouvre pas** : une panne d'une seconde ici laissait toute la file
    // « en attente » jusqu'au redémarrage.
    let mut said = false;
    let store = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match Store::open(root) {
            Ok(store) => break store,
            Err(source) => {
                if !std::mem::replace(&mut said, true) {
                    tracing::error!(%source, "store illisible : le facteur réessaie à chaque tic");
                }
                sleep_unless_woken(stop, wake, tick);
            }
        }
    };

    tracing::info!("facteur démarré");
    let mut said = false;
    while !stop.load(Ordering::Relaxed) {
        if outdated(&store) {
            if !std::mem::replace(&mut said, true) {
                tracing::error!("{}", crate::UPDATED);
            }
            sleep_unless_woken(stop, wake, tick);
            continue;
        }
        // Une seule heure pour le passage **et** pour le sommeil qui le suit : voir [`pause`].
        let looked = now();
        // Une panique hors d'une remise — la file, les comptes, l'annonce — ne concerne aucune
        // ligne : le fil dort son tic et regarde de nouveau. Celle d'une remise est tranchée plus
        // bas, par [`guarded`].
        let passed = catch_unwind(AssertUnwindSafe(|| {
            let sent = round(&store, stop, &now, remit);
            announce(&sent, on_sent);
            !sent.is_empty()
        }));
        let Ok(gone) = passed else {
            tracing::error!("panique du facteur entre deux messages : il reprend au prochain tic");
            sleep_unless_woken(stop, wake, tick);
            continue;
        };
        if gone {
            // Quelque chose est parti : peut-être qu'il en reste. Reboucler sans dormir plutôt
            // que d'attendre trente secondes entre deux messages d'un même lot.
            continue;
        }
        sleep_unless_woken(stop, wake, pause(&store, looked, SystemTime::now(), tick));
    }
}

/// Prévient une fois chaque compte dont un message est parti, dans l'ordre des départs.
fn announce(sent: &[AccountId], on_sent: &dyn Fn(AccountId)) {
    let mut told: Vec<AccountId> = Vec::new();
    for account in sent {
        if !told.contains(account) {
            told.push(*account);
            on_sent(*account);
        }
    }
}

/// Combien dormir : jusqu'à la prochaine ligne retenue, le tic au plus.
///
/// Une ligne déjà due qui n'est pas partie ne compte pas — [`Store::next_due`] ne regarde que
/// l'avenir — donc une ligne bloquée ne fait pas tourner la boucle à vide : elle attend le tic.
///
/// `looked` est l'heure à laquelle le passage a regardé la file, pas celle d'ici. Avec une seconde
/// lecture de l'horloge, une ligne devenue due entre les deux n'était ni prise par le passage ni vue
/// par le sommeil, et partait un tic plus tard.
fn pause(store: &Store, looked: i64, at: SystemTime, tick: Duration) -> Duration {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    match store.next_due(looked) {
        Ok(Some(due)) => {
            let due = Duration::from_secs(u64::try_from(due).unwrap_or(u64::MAX));
            due.saturating_sub(since)
                .saturating_add(AFTER_DUE)
                .min(tick)
        }
        Ok(None) => tick,
        Err(source) => {
            tracing::warn!(%source, "file illisible : le facteur attend le tic");
            tick
        }
    }
}

/// Un passage : remet ce qui est remettable, et rend le compte de chaque message parti.
///
/// Les comptes sont relus à chaque passage. C'est une lecture SQLite locale, et ça fait qu'un
/// compte configuré pendant que le démon tourne peut envoyer sans redémarrage.
fn round(
    store: &Store,
    stop: &AtomicBool,
    clock: &dyn Fn() -> i64,
    remit: &Remit,
) -> Vec<AccountId> {
    let pending = match store.deliverable(clock(), BATCH) {
        Ok(pending) => pending,
        Err(source) => {
            tracing::warn!(%source, "file illisible");
            return Vec::new();
        }
    };
    if pending.is_empty() {
        return Vec::new();
    }
    // Un compte incohérent est écarté, pas les autres : ses messages attendent, ceux des autres
    // partent. Voir `Store::usable_accounts`.
    let accounts = match store.usable_accounts() {
        Ok(accounts) => accounts,
        Err(source) => {
            tracing::warn!(%source, "comptes illisibles : rien ne peut partir");
            return Vec::new();
        }
    };

    let mut sent = Vec::new();
    for job in pending {
        if stop.load(Ordering::Relaxed) {
            // L'arrêt est relu **entre** deux messages, jamais au milieu d'un. Interrompre une
            // remise en cours créerait un doute que personne n'a demandé.
            break;
        }
        // Relu entre deux messages aussi : une remise peut durer des minutes.
        if outdated(store) {
            break;
        }
        // **L'heure est relue à chaque message.** Un lot de dix pièces jointes dure plus qu'un
        // jeton : l'heure du début du lot le faisait croire encore bon, et datait les reculs dans
        // le passé.
        let now = clock();
        if guarded(store, job.id, now, || {
            remit(store, &accounts, &job, now, stop)
        }) {
            sent.push(job.account);
        }
    }
    sent
}

/// Vrai si un mailcore plus récent a migré le store : **plus rien ne part d'ici**. Deux générations
/// de facteur sur une même file, dont une qui n'en connaît plus le schéma, c'est la porte d'un double
/// envoi. Les lignes attendent, telles quelles, le facteur neuf.
fn outdated(store: &Store) -> bool {
    store
        .require_current()
        .is_err_and(|it| it.is_newer_schema())
}

/// Remet un message sans laisser une panique emporter le facteur. Vrai s'il est parti — y compris
/// si la panique vient après : la copie dans « Envoyés » attend cette annonce.
///
/// Une panique dans une remise tuait le fil : plus aucun message ne partait, d'aucun compte, et la
/// file continuait de dire « EN ATTENTE ». La reprise, elle, a un piège : la ligne est encore
/// `sending`, donc remettable, et la même réponse du serveur ferait paniquer chaque passage.
/// **La ligne en cause sort donc de la file, et l'utilisateur décide** — voir [`set_aside`].
fn guarded(store: &Store, id: OutboxId, now: i64, remit: impl FnOnce() -> bool) -> bool {
    match catch_unwind(AssertUnwindSafe(remit)) {
        Ok(sent) => sent,
        Err(_) => {
            // La charge de la panique peut citer le serveur ou le message : ni le journal ni la
            // ligne ne la reçoivent. Son emplacement est dit par `maild::panics`.
            tracing::error!(
                job = id.0,
                "panique pendant une remise : aucune reprise automatique"
            );
            set_aside(store, id, now).unwrap_or_else(|source| {
                // La ligne reste `sending`. Rien ne part pour autant tant que le store refuse
                // d'écrire : une remise commence par une écriture, avant tout octet réseau.
                tracing::error!(job = id.0, %source, "ligne interrompue non consignée");
                false
            })
        }
    }
}

/// Le compte ne sait plus envoyer.
const NO_SENDING_SERVER: &str = "Ce compte n'a plus de serveur d'envoi : redonnez-en un dans \
                                 Paramètres → Comptes. Le message repartira ensuite tout seul. Ou \
                                 annulez-le.";

/// La ligne dont la remise a paniqué avant le corps : le serveur n'a rien.
const BROKE_BEFORE: &str = "Une erreur interne a interrompu cet envoi avant la remise du message : \
                            rien n'est parti. Il ne repartira pas de lui-même — « Renvoyer tel \
                            quel » le remet en file.";

/// La ligne dont la remise a paniqué pendant ou après le corps.
const BROKE_AFTER: &str = "Une erreur interne a interrompu cet envoi pendant la remise : le serveur \
                           a peut-être le message. Il ne repartira pas de lui-même — vérifiez vos \
                           messages envoyés avant de décider.";

/// Consigne une remise interrompue par une panique, **sur ce que la ligne dit après**. Vrai si elle
/// dit que le message est parti.
///
/// Sous le verrou de remise, comme toute remise : la ligne relue n'est alors celle de personne, et
/// un autre remettant qui l'aurait prise puis envoyée entre-temps l'a déjà écrite `sent`.
/// `committing` ne bouge pas — le critère 2 —, elle reçoit seulement sa phrase.
fn set_aside(store: &Store, id: OutboxId, now: i64) -> mailcore::Result<bool> {
    let _lock = store.lock_delivery()?;
    let Some(line) = store.outgoing(id)? else {
        return Ok(false);
    };
    match line.state {
        SendState::Queued | SendState::Sending => {
            store.record_attempt(id, SendState::Failed, now, Some(BROKE_BEFORE), None, true)?;
        }
        SendState::Committing => store.record_attempt(
            id,
            SendState::Committing,
            now,
            Some(BROKE_AFTER),
            None,
            false,
        )?,
        SendState::Sent => return Ok(true),
        SendState::Failed => {}
    }
    Ok(false)
}

/// Remet un message. Vrai s'il est parti.
///
/// Les échecs sont journalisés et **écrits dans la file** par `deliver_one` : c'est là que
/// l'utilisateur les lira, pas dans le journal du démon.
fn deliver(
    store: &Store,
    accounts: &[Account],
    job: &Outgoing,
    now: i64,
    stop: &AtomicBool,
) -> bool {
    let Some(account) = accounts.iter().find(|it| it.id == job.account) else {
        // Un compte supprimé emporte sa file par cascade, donc ce cas veut dire qu'un compte
        // existe sans être lisible. Le laisser en file plutôt que l'abandonner : le corriger
        // est une action de l'utilisateur.
        tracing::warn!(
            job = job.id.0,
            "compte introuvable : message laissé en file"
        );
        hold(
            store,
            job,
            now,
            "Le compte de ce message est illisible dans le store : le message attend. \
             `mail doctor` dit ce qui ne va pas.",
        );
        return false;
    };
    let (Some(reading), Some(submission)) = (&account.server, &account.submission) else {
        tracing::warn!(
            job = job.id.0,
            compte = account.id.0,
            "compte sans serveur d'envoi : message laissé en file"
        );
        hold(store, job, now, NO_SENDING_SERVER);
        return false;
    };

    // Le secret est celui de la lecture, et le branchement sur le mécanisme est chez
    // `mailauth` : deux copies finiraient par ne plus lire la même entrée de trousseau.
    let secret = match mailauth::session::secret_for(
        &reading.host,
        &reading.username,
        submission.auth.as_str(),
        now,
    ) {
        Ok(secret) => secret,
        Err(source) => {
            tracing::warn!(job = job.id.0, source = %source.for_log(), "secret indisponible");
            hold(store, job, now, unauthenticated(&source));
            return false;
        }
    };

    let mut renew = |refused: &str| {
        mailauth::session::renew_access(&reading.host, &reading.username, refused, now)
            .inspect_err(|source| {
                let source = source.for_log();
                tracing::warn!(job = job.id.0, %source, "jeton refusé, non remplacé");
            })
            .ok()
    };
    let mut transport = Submitter::new(submission, Credential::for_auth(submission.auth, &secret))
        .renewing(&mut renew);
    // L'arrêt ne coupe pas une remise : il borne l'attente d'une base occupée après l'accord du serveur.
    let outcome = deliver_one_until(store, &mut transport, job, now, &|| {
        stop.load(Ordering::Relaxed)
    });
    settled(store, job, now, outcome)
}

/// Ce que le facteur fait de l'issue d'une remise. Vrai si le message est parti.
fn settled(store: &Store, job: &Outgoing, now: i64, outcome: mailsmtp::Result<Outcome>) -> bool {
    match outcome {
        Ok(Outcome::Sent) => true,
        Ok(Outcome::Doubtful) => {
            // Journalisé en `warn` parce que c'est le seul état qui demande un humain. Le
            // texte que l'utilisateur lira, lui, est dans la ligne de file.
            tracing::warn!(
                job = job.id.0,
                "envoi douteux : aucune reprise automatique, décision attendue"
            );
            false
        }
        Ok(Outcome::NoLongerDue) => {
            // Annulée, remise par un autre remettant, reportée ou tranchée depuis la lecture du
            // lot : rien n'est parti, et ce n'est pas un échec.
            tracing::debug!(job = job.id.0, "ligne plus à remettre");
            false
        }
        Ok(other) => {
            tracing::info!(job = job.id.0, outcome = ?other, "envoi non abouti");
            false
        }
        Err(source) => {
            // Rien n'est parti, et la ligne n'a pas bougé : sans la mettre de côté, elle revenait
            // en tête de chaque lot, et dix de ces lignes arrêtaient tous les envois.
            tracing::warn!(job = job.id.0, %source, "remise impossible");
            hold(
                store,
                job,
                now,
                &format!(
                    "Ce message n'a pas pu être préparé pour l'envoi : {source}. Il réessaiera de \
                     lui-même dans quelques minutes ; si ça dure, annulez-le et réécrivez-le."
                ),
            );
            false
        }
    }
}

/// Combien de temps une ligne qui ne peut pas être tentée reste de côté, en secondes.
///
/// Cinq minutes : assez pour sortir la ligne des lots — les lignes saines passent devant — et
/// pour ne pas redemander un jeton mort au fournisseur toutes les trente secondes ; assez court
/// pour qu'un compte réparé ne laisse pas son message attendre longtemps.
const HELD_BACK: i64 = 5 * 60;

/// Écrit sur la ligne pourquoi elle ne part pas, et la met de côté. Voir `Store::hold_queued`.
///
/// Jusqu'au 2026-10-19, ces cas n'étaient dits qu'au journal du démon : la coquille affichait
/// « EN ATTENTE » pour toujours, sans phrase ni bouton, après avoir promis un départ dans dix
/// secondes — et dix lignes ainsi bloquées empêchaient tout envoi, de tous les comptes.
fn hold(store: &Store, job: &Outgoing, now: i64, note: &str) {
    release(store, job);
    if let Err(source) = store.hold_queued(job.id, note, now.saturating_add(HELD_BACK)) {
        tracing::warn!(job = job.id.0, %source, "la raison de l'attente n'a pas pu être écrite");
    }
}

/// Remet en attente une ligne `sending` dont le remettant est mort.
///
/// [`Store::hold_queued`] ne touche que les lignes `queued`, et une ligne `sending` est remettable
/// elle aussi : sans ça, elle n'était jamais mise de côté et occupait chaque lot. C'est **sous le
/// verrou de remise** seulement que `sending` veut dire « remettant mort » — un vivant le tient. Et
/// jamais `committing`, qui est un doute.
fn release(store: &Store, job: &Outgoing) {
    let stuck = || {
        store
            .outgoing(job.id)
            .is_ok_and(|it| it.is_some_and(|it| it.state == SendState::Sending))
    };
    // Une première lecture sans verrou : le prendre à chaque fois attendrait un autre remettant
    // pour rien.
    if !stuck() {
        return;
    }
    let released = store.lock_delivery().and_then(|_lock| {
        if stuck() {
            store.commit_outgoing(job.id, SendState::Queued)?;
        }
        Ok(())
    });
    if let Err(source) = released {
        tracing::warn!(job = job.id.0, %source, "ligne interrompue non remise en attente");
    }
}

/// La phrase d'une remise qui n'a pas pu s'authentifier, **après** avoir su pourquoi.
///
/// Chaque phrase dit quoi faire, et elle ne promet un départ que là où il viendra sans
/// l'utilisateur : un refus passager du réseau, pas un jeton retiré.
fn unauthenticated(error: &mailauth::Error) -> &'static str {
    match error {
        mailauth::Error::Consent { .. } => {
            "Ce compte n'est plus autorisé : redonnez l'accès dans Paramètres → Comptes → « Autoriser \
             l'accès… », sur l'ordinateur qui relève le courrier, ou par \
             `mail account add … --renew`. Le message repartira ensuite tout seul. Ou annulez-le."
        }
        mailauth::Error::NotFound { .. } | mailauth::Error::Empty => {
            "Le mot de passe ou l'autorisation de ce compte manque : redonnez-les dans Paramètres → \
             Comptes, sur l'ordinateur qui relève le courrier, ou par `mail account add`. Le message \
             repartira ensuite tout seul. Ou annulez-le."
        }
        mailauth::Error::Tls { .. } => {
            "La connexion sécurisée au fournisseur a échoué au moment de confirmer l'accès : rien n'est \
             parti, le message réessaiera tout seul. Si ça dure, annulez-le."
        }
        mailauth::Error::Network(_) => {
            "Le fournisseur n'a pas pu être joint pour confirmer l'accès : le message \
             réessaiera tout seul dans quelques minutes."
        }
        mailauth::Error::Unavailable(_) => {
            "Le coffre du système n'a pas rendu le mot de passe : le message réessaiera dans \
             quelques minutes. Si ça dure, le journal dit pourquoi."
        }
        _ => {
            "Le compte n'a pas pu s'authentifier auprès du fournisseur : le message attend. \
             Dans Paramètres → Comptes, changez son mot de passe ou redonnez l'accès, ou annulez le \
             message."
        }
    }
}

/// Dort `pause` au plus, jusqu'à un réveil, ou jusqu'à l'arrêt.
///
/// Le booléen est **consommé** au réveil. Sans ça, un `nudge` posé pendant un passage ferait
/// tourner la boucle en continu : le passage suivant trouverait le drapeau encore levé, ne
/// dormirait pas, et recommencerait.
pub(crate) fn sleep_unless_woken(
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    pause: Duration,
) {
    let (posted, condvar) = wake;
    let Ok(mut held) = posted.lock() else {
        // Le mutex est empoisonné : un autre fil a paniqué en le tenant. Dormir sans lui plutôt
        // que de tourner à vide — la boucle continue de fonctionner, seulement sans réveil
        // immédiat.
        std::thread::sleep(pause);
        return;
    };
    if *held {
        *held = false;
        return;
    }
    let outcome = condvar.wait_timeout(held, pause);
    if let Ok((mut held, _)) = outcome {
        *held = false;
    }
    // `stop` est relu par la boucle appelante : le `nudge` de `Postman::stop` a réveillé.
    let _ = stop;
}

/// Secondes Unix.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{AFTER_DUE, Postman, TICK, announce, pause, sleep_unless_woken};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, UNIX_EPOCH};

    fn wake() -> Arc<(Mutex<bool>, Condvar)> {
        Arc::new((Mutex::new(false), Condvar::new()))
    }

    /// Un store avec un vrai compte de lecture **sans serveur d'envoi**, et un message au
    /// magasin. Un compte sans serveur du tout est tenu pour incohérent et écarté avant, ce qui
    /// exercerait une autre branche. Le facteur ne peut rien remettre pour lui : il met la
    /// ligne de côté en disant pourquoi, ce qui se voit sans serveur SMTP.
    fn without_submission() -> (
        tempfile::TempDir,
        camino::Utf8PathBuf,
        mailcore::Store,
        mailcore::AccountId,
        mailcore::BlobHash,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let store = mailcore::Store::open(&root).unwrap();
        let account = {
            let writer = store.writer().unwrap();
            let id = writer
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
            writer.commit().unwrap();
            id
        };
        let blob = store
            .blobs()
            .put(b"From: marie@exemple.fr\r\n\r\nbonjour\r\n")
            .unwrap()
            .hash;
        (dir, root, store, account, blob)
    }

    /// Un transport qui panique avant la frontière du doute, ou juste après l'avoir passée.
    struct Exploding {
        after_the_frontier: bool,
    }

    impl mailsmtp::queue::Transport for Exploding {
        fn deliver(
            &mut self,
            _job: &mailcore::Outgoing,
            _body: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            if self.after_the_frontier {
                frontier()?;
            }
            panic!("panique voulue par le test, avec un secret-du-serveur");
        }
    }

    /// Un transport qui réussit.
    struct Accepting;

    impl mailsmtp::queue::Transport for Accepting {
        fn deliver(
            &mut self,
            _job: &mailcore::Outgoing,
            _body: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            frontier()
        }
    }

    #[test]
    fn a_panic_costs_one_line_and_never_replays_it() {
        // Le facteur entier, contre un transport qui panique : sur la première ligne avant le
        // corps, sur la deuxième pendant. La troisième doit partir — le fil mourait à la première.
        let (_dir, root, store, account, blob) = without_submission();
        let queue = || {
            store
                .enqueue(
                    account,
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    42,
                    super::now(),
                    None,
                )
                .unwrap()
        };
        let (before, during, sound) = (queue(), queue(), queue());
        let tried = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&tried);
        let postman = Postman::start_with(
            &root,
            |_| {},
            Box::new(move |store, _, job, now, _| {
                told.lock().unwrap().push(job.id);
                let mut exploding = Exploding {
                    after_the_frontier: job.id == during,
                };
                let transport: &mut dyn mailsmtp::queue::Transport =
                    if job.id == before || job.id == during {
                        &mut exploding
                    } else {
                        &mut Accepting
                    };
                mailsmtp::queue::deliver_one(store, transport, job, now)
                    .is_ok_and(|it| it == mailsmtp::queue::Outcome::Sent)
            }),
            TICK,
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        let sent = |id| {
            while store.outgoing(id).unwrap().unwrap().state != mailcore::SendState::Sent {
                assert!(
                    std::time::Instant::now() < deadline,
                    "le facteur ne remet plus rien"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        sent(sound);

        // **Aucune boucle.** Une quatrième ligne fait faire au facteur un passage entier de plus :
        // il ne reprend ni l'une ni l'autre.
        let last = queue();
        postman.nudge();
        sent(last);
        postman.stop();
        assert_eq!(*tried.lock().unwrap(), [before, during, sound, last]);

        // Avant le corps : rien n'est parti, un clic renvoie. Pendant : le doute reste un doute.
        let line = store.outgoing(before).unwrap().unwrap();
        assert_eq!(line.state, mailcore::SendState::Failed);
        assert!(line.resendable);
        let said = line.last_error.unwrap();
        assert!(
            said.contains("rien n'est parti") && said.contains("Renvoyer"),
            "{said}"
        );
        assert!(!said.contains("secret-du-serveur"), "{said}");

        let line = store.outgoing(during).unwrap().unwrap();
        assert_eq!(line.state, mailcore::SendState::Committing);
        assert!(!line.resendable);
        assert!(line.last_error.unwrap().contains("peut-être"));

        // Le geste promis marche : la ligne renvoyée est de nouveau remettable.
        assert!(store.retry_outgoing(before).unwrap());
        assert_eq!(store.deliverable(super::now(), 10).unwrap()[0].id, before);
    }

    /// Une ligne en file, remise par un transport qui panique. Rend la ligne telle qu'elle reste.
    fn after_a_panic(after_the_frontier: bool) -> (mailcore::Outgoing, Vec<mailcore::Outgoing>) {
        let (_dir, _root, store, account, blob) = without_submission();
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                1_000,
                None,
            )
            .unwrap();
        let job = store.outgoing(id).unwrap().unwrap();
        assert!(!super::guarded(&store, id, 1_000, || {
            let mut transport = Exploding { after_the_frontier };
            mailsmtp::queue::deliver_one(&store, &mut transport, &job, 1_000).is_ok()
        }));
        let left = store.deliverable(i64::from(u32::MAX), 10).unwrap();
        (store.outgoing(id).unwrap().unwrap(), left)
    }

    #[test]
    fn a_panic_before_the_frontier_fails_the_line_and_offers_to_resend() {
        let (line, deliverable) = after_a_panic(false);
        assert_eq!(line.state, mailcore::SendState::Failed);
        assert!(line.resendable);
        assert!(deliverable.is_empty(), "elle repartirait d'elle-même");
    }

    #[test]
    fn a_panic_past_the_frontier_leaves_the_doubt_and_never_resends() {
        let (line, deliverable) = after_a_panic(true);
        assert_eq!(line.state, mailcore::SendState::Committing);
        assert!(!line.resendable);
        assert!(deliverable.is_empty(), "elle repartirait d'elle-même");
    }

    /// Un autre remettant tient le verrou, la remise d'ici échoue, et l'autre finit par envoyer. Rend
    /// ce qu'a rendu `failing`, qui doit avoir attendu, et la ligne telle qu'elle reste.
    fn while_another_delivers<T: Send + 'static>(
        failing: impl FnOnce(&mailcore::Store, &mailcore::Outgoing) -> T + Send + 'static,
    ) -> (T, mailcore::Outgoing) {
        let (_dir, root, store, account, blob) = without_submission();
        let to = ["jean@ailleurs.invalid".to_owned()];
        let id = store
            .enqueue(account, blob, "marie@exemple.invalid", &to, 42, 1_000, None)
            .unwrap();
        let lock = store.lock_delivery().unwrap();
        assert!(
            store
                .claim_outgoing(id, mailcore::SendState::Queued)
                .unwrap()
        );
        let job = store.outgoing(id).unwrap().unwrap();
        let (told, heard) = std::sync::mpsc::channel();
        let here = std::thread::spawn(move || {
            let store = mailcore::Store::open(&root).unwrap();
            told.send(failing(&store, &job)).unwrap();
        });
        assert!(
            heard.recv_timeout(Duration::from_millis(500)).is_err(),
            "la ligne d'un autre remettant a été décidée sans attendre le verrou"
        );
        assert_eq!(
            store.outgoing(id).unwrap().unwrap().state,
            mailcore::SendState::Sending
        );
        assert!(store.cross_frontier(id).unwrap());
        store
            .commit_outgoing(id, mailcore::SendState::Sent)
            .unwrap();
        drop(lock);
        let said = heard.recv_timeout(Duration::from_secs(300)).unwrap();
        here.join().unwrap();
        (said, store.outgoing(id).unwrap().unwrap())
    }

    #[test]
    fn a_panic_never_overwrites_what_another_deliverer_is_sending() {
        // Sans le verrou, la ligne passait `failed`, renvoi proposé, sur un message en train de partir.
        let (sent, line) = while_another_delivers(|store, job| {
            super::guarded(store, job.id, 1_000, || {
                panic!("panique voulue par le test")
            })
        });
        assert!(sent, "le message est parti, et l'annonce ne le dit pas");
        assert_eq!(line.state, mailcore::SendState::Sent);
        assert!(!line.resendable && line.last_error.is_none(), "{line:?}");
    }

    #[test]
    fn holding_back_never_requeues_what_another_deliverer_is_sending() {
        let ((), line) = while_another_delivers(|store, job| {
            super::hold(store, job, 1_000, "en attente");
        });
        assert_eq!(line.state, mailcore::SendState::Sent);
        assert!(line.last_error.is_none(), "{line:?}");
    }

    /// Un facteur dont le transport accepte tout.
    fn accepting(root: &camino::Utf8Path) -> Postman {
        Postman::start_with(
            root,
            |_| {},
            Box::new(|store, _, job, now, _| {
                mailsmtp::queue::deliver_one(store, &mut Accepting, job, now)
                    .is_ok_and(|it| it == mailsmtp::queue::Outcome::Sent)
            }),
            TICK,
        )
    }

    /// Réveille le facteur jusqu'à ce que la ligne soit partie.
    fn wait_sent(postman: &Postman, store: &mailcore::Store, id: mailcore::OutboxId) {
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        while store.outgoing(id).unwrap().unwrap().state != mailcore::SendState::Sent {
            assert!(std::time::Instant::now() < deadline, "rien n'est parti");
            postman.nudge();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_base_held_after_an_acceptance_freezes_neither_a_cancellation_nor_another_account() {
        // Le serveur a pris le premier message, et un autre écrivain tient la base : le facteur
        // réessaie d'écrire « parti » pendant cinq minutes au plus. La base libérée, l'annulation
        // d'un message en attente aboutit, et celui d'un autre compte part sans attendre un tic.
        let (_dir, root, store, account, blob) = without_submission();
        let other = {
            let writer = store.writer().unwrap();
            let id = writer
                .upsert_account(mailcore::AccountKind::Imap.as_str(), "autre")
                .unwrap();
            writer.commit().unwrap();
            id
        };
        let queue = |account, until| {
            store
                .enqueue(
                    account,
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    42,
                    super::now(),
                    until,
                )
                .unwrap()
        };
        let accepted = queue(account, None);
        let recalled = queue(account, Some(super::now() + 86_400));
        let elsewhere = queue(other, None);

        let (taken, was_taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(Some(released));
        let tried = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&tried);
        let base = root.clone();
        let postman = Postman::start_with(
            &root,
            |_| {},
            Box::new(move |store, _, job, now, stop| {
                told.lock().unwrap().push(job.id);
                let mut transport = ThenHeld {
                    root: base.clone(),
                    taken: taken.clone(),
                    released: released.lock().unwrap().take(),
                };
                mailsmtp::queue::deliver_one_until(store, &mut transport, job, now, &|| {
                    stop.load(std::sync::atomic::Ordering::Relaxed)
                })
                .is_ok_and(|it| it == mailsmtp::queue::Outcome::Sent)
            }),
            Duration::from_secs(900),
        );
        was_taken.recv_timeout(Duration::from_secs(300)).unwrap();
        // Au-delà de l'attente de SQLite, cinq secondes : c'est bien le réessai qui travaille.
        std::thread::sleep(Duration::from_millis(5_600));
        assert_eq!(
            store.outgoing(accepted).unwrap().unwrap().state,
            mailcore::SendState::Committing
        );
        drop(release);

        assert!(store.cancel_outgoing(recalled).unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        while store.outgoing(elsewhere).unwrap().unwrap().state != mailcore::SendState::Sent {
            assert!(
                std::time::Instant::now() < deadline,
                "l'autre compte attend"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        postman.stop();
        assert_eq!(
            store.outgoing(accepted).unwrap().unwrap().state,
            mailcore::SendState::Sent
        );
        assert_eq!(*tried.lock().unwrap(), [accepted, elsewhere]);
    }

    /// Accepte, puis fait tenir la base par un autre écrivain jusqu'à la fermeture du canal.
    struct ThenHeld {
        root: camino::Utf8PathBuf,
        taken: std::sync::mpsc::Sender<()>,
        released: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl mailsmtp::queue::Transport for ThenHeld {
        fn deliver(
            &mut self,
            _job: &mailcore::Outgoing,
            _body: &mut dyn std::io::Read,
            frontier: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            frontier()?;
            let Some(released) = self.released.take() else {
                return Ok(());
            };
            let (root, taken) = (self.root.clone(), self.taken.clone());
            let (ready, is_ready) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let store = mailcore::Store::open(&root).unwrap();
                let writer = store.writer().unwrap();
                // La transaction est différée : c'est la première écriture qui prend le verrou.
                writer
                    .upsert_account(mailcore::AccountKind::Imap.as_str(), "écrivain")
                    .unwrap();
                ready.send(()).unwrap();
                taken.send(()).unwrap();
                let _ = released.recv_timeout(Duration::from_secs(250));
                drop(writer);
            });
            is_ready.recv().unwrap();
            Ok(())
        }
    }

    #[test]
    fn a_store_migrated_by_a_newer_binary_stops_the_postman() {
        let (_dir, root, store, account, blob) = without_submission();
        let queue = || {
            store
                .enqueue(
                    account,
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    42,
                    super::now(),
                    None,
                )
                .unwrap()
        };
        let postman = accepting(&root);
        let first = queue();
        wait_sent(&postman, &store, first);

        // Un binaire plus récent passe par là, sur sa propre connexion.
        let newer = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
        let ours: u32 = newer
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        newer.pragma_update(None, "user_version", ours + 1).unwrap();
        let second = queue();
        for _ in 0..20 {
            postman.nudge();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            store.outgoing(second).unwrap().unwrap().state,
            mailcore::SendState::Queued,
            "l'ancien facteur envoie encore"
        );
        // Et un lot déjà lu s'arrête avant son premier message.
        let never = |_: &mailcore::Store,
                     _: &[mailcore::Account],
                     _: &mailcore::Outgoing,
                     _: i64,
                     _: &AtomicBool|
         -> bool { panic!("une remise sur un store migré") };
        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(super::round(&store, &stop, &super::now, &never).is_empty());
        assert_eq!(
            store.outgoing(second).unwrap().unwrap().state,
            mailcore::SendState::Queued
        );

        // Contrôle inverse : c'est bien la version qui le retenait.
        newer.pragma_update(None, "user_version", ours).unwrap();
        wait_sent(&postman, &store, second);
        postman.stop();
    }

    #[test]
    fn a_postman_whose_first_opening_fails_tries_again() {
        let (dir, _root, store, account, blob) = without_submission();
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                super::now(),
                None,
            )
            .unwrap();
        // Le store n'est pas encore à sa place : un fichier occupe le nom du dossier.
        let place = camino::Utf8PathBuf::from_path_buf(dir.path().join("ailleurs")).unwrap();
        std::fs::write(&place, b"").unwrap();
        drop(store);
        let postman = accepting(&place);
        std::thread::sleep(Duration::from_millis(300));
        assert!(mailcore::Store::open(&place).is_err());
        std::fs::remove_file(&place).unwrap();
        std::fs::create_dir(&place).unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let entry = entry.unwrap();
            if entry.path() != place.as_std_path() {
                std::fs::rename(
                    entry.path(),
                    place.join(entry.file_name().to_str().unwrap()),
                )
                .unwrap();
            }
        }
        let store = mailcore::Store::open(&place).unwrap();
        wait_sent(&postman, &store, id);
        postman.stop();
    }

    #[test]
    fn a_line_already_sent_when_the_panic_comes_stays_sent() {
        // La panique est relue sur la ligne, pas supposée.
        let (_dir, _root, store, account, blob) = without_submission();
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                1_000,
                None,
            )
            .unwrap();
        let sent = super::guarded(&store, id, 1_000, || {
            store
                .record_attempt(id, mailcore::SendState::Sent, 1_000, None, None, false)
                .unwrap();
            panic!("panique voulue par le test")
        });
        assert!(sent, "la copie dans « Envoyés » attendrait");
        let line = store.outgoing(id).unwrap().unwrap();
        assert_eq!(line.state, mailcore::SendState::Sent);
        assert!(line.last_error.is_none());
    }

    #[test]
    fn each_account_that_sent_is_told_once_in_the_order_of_departures() {
        let told = std::cell::RefCell::new(Vec::new());
        let sent = [3, 1, 3, 3, 2, 1].map(mailcore::AccountId);
        announce(&sent, &|account| told.borrow_mut().push(account.0));
        assert_eq!(told.into_inner(), vec![3, 1, 2]);

        let told = std::cell::RefCell::new(Vec::new());
        announce(&[], &|account| told.borrow_mut().push(account.0));
        assert!(told.into_inner().is_empty(), "rien de parti, rien à dire");
    }

    #[test]
    fn a_held_line_wakes_the_postman_at_its_time_not_at_the_tick() {
        // **Le message qui partait au bout de trente secondes.** `outbox.send` retient dix
        // secondes et réveille le facteur, qui ne trouve alors rien de remettable et se
        // rendormait son tic entier. Mesuré le 2026-12-09 sur le démon du serveur : 30 à 31 s
        // entre la mise en file et le départ, sur cinq comptes.
        //
        // La ligne est retenue deux secondes. Le facteur, démarré avant, doit la prendre
        // d'elle-même à son heure ; sans serveur d'envoi, la prendre se voit à sa phrase.
        let (_dir, root, store, account, blob) = without_submission();
        let held_until = super::now() + 2;
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                super::now(),
                Some(held_until),
            )
            .unwrap();
        // Un tic d'un quart d'heure : la ligne prise avant cinq minutes ne l'est pas par lui.
        let postman = Postman::start_with(
            &root,
            |_| {},
            Box::new(super::deliver),
            Duration::from_secs(900),
        );

        let started = std::time::Instant::now();
        let taken = loop {
            let line = store.outgoing(id).unwrap().unwrap();
            if line.last_error.is_some() {
                break true;
            }
            if started.elapsed() > Duration::from_secs(300) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        postman.stop();
        assert!(
            taken,
            "la ligne retenue n'a pas été prise à son heure : le facteur dort son tic"
        );
        assert!(
            super::now() >= held_until,
            "la ligne a été prise avant la fin de sa rétractation"
        );
    }

    #[test]
    fn the_pause_runs_to_the_next_held_line_and_never_past_the_tick() {
        let (_dir, _root, store, account, blob) = without_submission();
        let at = |seconds: u64, millis: u64| {
            UNIX_EPOCH + Duration::from_secs(seconds) + Duration::from_millis(millis)
        };
        let hold = |until: Option<i64>| {
            store
                .enqueue(
                    account,
                    blob,
                    "marie@exemple.fr",
                    &["jean@ailleurs.fr".to_owned()],
                    42,
                    1_000,
                    until,
                )
                .unwrap()
        };

        assert_eq!(
            pause(&store, 1_000, at(1_000, 0), TICK),
            TICK,
            "file vide : le tic"
        );

        // Une ligne due qui n'est pas partie ne raccourcit rien : sinon une ligne bloquée ferait
        // tourner la boucle à vide.
        hold(Some(1_000));
        assert_eq!(pause(&store, 1_000, at(1_000, 400), TICK), TICK);

        // Due à 1 010 : réveil juste après 1 010,000, pas à 1 010,400 ni à 1 011.
        hold(Some(1_010));
        assert_eq!(
            pause(&store, 1_000, at(1_000, 400), TICK),
            Duration::from_millis(9_600) + AFTER_DUE
        );

        // Le tic reste le plafond : une ligne retenue loin ne fait pas dormir plus longtemps
        // que le filet qui rattrape les autres processus.
        let (_dir2, _root2, far, account2, blob2) = without_submission();
        far.enqueue(
            account2,
            blob2,
            "marie@exemple.fr",
            &["jean@ailleurs.fr".to_owned()],
            42,
            1_000,
            Some(1_000 + 3_600),
        )
        .unwrap();
        assert_eq!(pause(&far, 1_000, at(1_000, 0), TICK), TICK);
    }

    #[test]
    fn a_line_that_falls_due_during_the_round_does_not_wait_for_the_tick() {
        // Le passage regarde à 1 002 et ne trouve rien ; la ligne devient due à 1 003, avant que
        // le sommeil ne soit calculé. Elle est à prendre tout de suite.
        let (_dir, _root, store, account, blob) = without_submission();
        store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                1_000,
                Some(1_003),
            )
            .unwrap();
        assert!(store.deliverable(1_002, 10).unwrap().is_empty());
        let after = UNIX_EPOCH + Duration::from_millis(1_003_100);
        assert_eq!(pause(&store, 1_002, after, TICK), AFTER_DUE);
        // Le passage suivant la voit ; si elle reste bloquée, elle attend le tic, sans boucle à vide.
        assert_eq!(store.deliverable(1_003, 10).unwrap().len(), 1);
        assert_eq!(pause(&store, 1_003, after, TICK), TICK);
    }

    #[test]
    fn a_nudge_posted_before_the_sleep_returns_at_once() {
        // La course qui compte : `outbox.send` réveille pendant que le fil travaille encore, et
        // le fil arrive au sommeil après. Sans le drapeau, il dormirait trente secondes avec un
        // message en file — une interface qui a l'air de n'avoir rien fait.
        let wake = wake();
        if let Ok(mut posted) = wake.0.lock() {
            *posted = true;
        }
        let stop = AtomicBool::new(false);

        let started = std::time::Instant::now();
        sleep_unless_woken(&stop, &wake, Duration::from_secs(900));
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "le réveil posé d'avance a été perdu : {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_flag_is_consumed_so_the_loop_does_not_spin() {
        // Sans la consommation, le passage suivant trouverait le drapeau encore levé et la
        // boucle tournerait en continu — un démon au repos à 100 % d'un cœur.
        let wake = wake();
        if let Ok(mut posted) = wake.0.lock() {
            *posted = true;
        }
        let stop = AtomicBool::new(false);
        sleep_unless_woken(&stop, &wake, TICK);

        assert!(
            !*wake.0.lock().unwrap(),
            "le drapeau de réveil n'a pas été consommé"
        );
    }

    #[test]
    fn a_nudge_from_another_thread_wakes_the_sleeper() {
        let wake = wake();
        let stop = Arc::new(AtomicBool::new(false));
        let nudger = Arc::clone(&wake);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if let Ok(mut posted) = nudger.0.lock() {
                *posted = true;
            }
            nudger.1.notify_all();
        });

        let started = std::time::Instant::now();
        sleep_unless_woken(&stop, &wake, Duration::from_secs(900));
        assert!(
            started.elapsed() < Duration::from_secs(300),
            "le dormeur n'a pas été réveillé : {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_postman_on_an_unreadable_store_stops_by_itself_without_panicking() {
        // Un store illisible est une panne du système, pas une raison de faire tomber le démon :
        // le reste de l'API sert encore ce qui est déjà chargé.
        let postman = Postman::start(
            camino::Utf8Path::new("F:/ce-chemin-n-existe-pas/mailcore-test"),
            |_| {},
        );
        postman.stop();
    }

    #[test]
    fn a_line_that_cannot_be_tried_says_why_and_lets_the_others_pass() {
        // **La file qui se taisait.** Un compte sans serveur d'envoi — ou un jeton mort, que ce
        // test ne peut pas fabriquer sans trousseau : la branche est la même. Le facteur ne le
        // disait qu'à son journal ; la ligne restait « EN ATTENTE » sans phrase, et dix lignes
        // ainsi suffisaient à remplir chaque lot : plus rien ne partait, d'aucun compte.
        let (_dir, _root, store, account, blob) = without_submission();
        let start = super::now();
        let ids: Vec<mailcore::OutboxId> = (0..11)
            .map(|_| {
                store
                    .enqueue(
                        account,
                        blob,
                        "marie@exemple.fr",
                        &["jean@ailleurs.fr".to_owned()],
                        42,
                        start,
                        None,
                    )
                    .unwrap()
            })
            .collect();

        let stop = std::sync::atomic::AtomicBool::new(false);
        assert!(super::round(&store, &stop, &super::now, &super::deliver).is_empty());

        for id in &ids[..10] {
            let line = store.outgoing(*id).unwrap().unwrap();
            assert_eq!(line.state, mailcore::SendState::Queued);
            assert_eq!(line.attempts, 0, "une tentative comptée sans avoir eu lieu");
            let note = line.last_error.unwrap_or_default();
            assert!(
                note.contains("serveur d'envoi") && note.contains("annulez"),
                "la phrase ne dit pas quoi faire : {note}"
            );
            assert!(
                line.retry_after.is_some_and(|at| at > start),
                "la ligne n'a pas été mise de côté"
            );
        }
        // Le onzième, resté hors du lot, passe en tête : les lignes bloquées ne l'affament plus.
        let next: Vec<mailcore::OutboxId> = store
            .deliverable(super::now(), 10)
            .unwrap()
            .iter()
            .map(|it| it.id)
            .collect();
        assert_eq!(next, vec![ids[10]]);
    }

    #[test]
    fn the_sentence_after_an_authentication_failure_names_the_gesture() {
        // Un jeton mort se répare dans Paramètres, pas en attendant : la phrase ne doit pas
        // promettre un départ qui ne viendra pas. Un refus du réseau, si.
        let consent = super::unauthenticated(&mailauth::Error::Consent {
            reason: "invalid_grant".to_owned(),
        });
        assert!(consent.contains("« Autoriser l'accès… »"), "{consent}");
        let missing = super::unauthenticated(&mailauth::Error::Empty);
        let sentences = [consent, missing, super::NO_SENDING_SERVER];
        for said in sentences {
            // Le chemin entier, et où il se trouve quand le courrier est ailleurs.
            assert!(said.contains("Paramètres → Comptes"), "{said}");
            for word in ["jeton", "secret", "démon", "consentement"] {
                assert!(!said.contains(word), "{word} : {said}");
            }
        }
        assert!(super::BROKE_BEFORE.contains("« Renvoyer tel quel »"));
        let network = super::unauthenticated(&mailauth::Error::Network(std::io::Error::from(
            std::io::ErrorKind::TimedOut,
        )));
        assert!(network.contains("réessaiera"), "{network}");
        assert!(!network.contains("Paramètres"), "{network}");
        let stranger = super::unauthenticated(&mailauth::Error::Tls {
            reason: String::new(),
        });
        assert!(stranger.contains("connexion sécurisée"), "{stranger}");
        assert!(!stranger.contains("joint"), "{stranger}");
    }

    #[test]
    fn stopping_a_postman_that_never_started_is_not_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let postman = Postman::start(&root, |_| {});
        // Deux `nudge` avant l'arrêt : l'un pendant que le fil s'installe, l'autre après.
        postman.nudge();
        postman.nudge();
        postman.stop();
    }

    /// Met une ligne en file, dont le corps est `blob`.
    fn queue(
        store: &mailcore::Store,
        account: mailcore::AccountId,
        blob: mailcore::BlobHash,
    ) -> mailcore::OutboxId {
        store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                42,
                1_000,
                None,
            )
            .unwrap()
    }

    /// Un transport qui ne doit jamais servir.
    struct Never;

    impl mailsmtp::Transport for Never {
        fn deliver(
            &mut self,
            _: &mailcore::Outgoing,
            _: &mut dyn std::io::Read,
            _: &mut dyn FnMut() -> mailsmtp::Result<()>,
        ) -> mailsmtp::Result<()> {
            panic!("rien ne devait être remis");
        }
    }

    #[test]
    fn messages_whose_body_is_gone_do_not_stop_the_others() {
        // **Dix corps absents arrêtaient tous les envois de tous les comptes.** `deliver_one` rend
        // une erreur sans toucher à la ligne, et le lot de dix se remplissait des mêmes pour
        // toujours. L'une d'elles est restée `sending` d'une mort précédente.
        let (_dir, _root, store, account, blob) = without_submission();
        let gone = mailcore::BlobHash::from_bytes([9_u8; 32]);
        let lost: Vec<_> = (0..10).map(|_| queue(&store, account, gone)).collect();
        store
            .commit_outgoing(lost[3], mailcore::SendState::Sending)
            .unwrap();
        let healthy = queue(&store, account, blob);

        let first = store.deliverable(2_000, super::BATCH).unwrap();
        assert!(
            first.iter().all(|it| it.id != healthy),
            "le cas n'est pas posé"
        );
        for job in &first {
            assert!(!super::settled(
                &store,
                job,
                2_000,
                mailsmtp::deliver_one(&store, &mut Never, job, 2_000)
            ));
        }
        let next = store.deliverable(2_000, super::BATCH).unwrap();
        assert_eq!(
            next.iter().map(|it| it.id).collect::<Vec<_>>(),
            [healthy],
            "le message sain attend toujours"
        );
        for id in lost {
            let line = store.outgoing(id).unwrap().unwrap();
            // Gardé, annulable, et sa raison écrite.
            assert_eq!(line.state, mailcore::SendState::Queued);
            assert_eq!(line.attempts, 0);
            assert!(line.last_error.unwrap().contains("corps absent"));
        }
    }

    #[test]
    fn an_error_after_the_frontier_never_puts_the_message_back_in_the_queue() {
        // `sent` n'a pas pu s'écrire : le serveur a le message, et la remise rend une erreur. La mise
        // de côté des lignes sans corps passe par le même chemin, et ne doit pas toucher celle-ci.
        let (_dir, _root, store, account, blob) = without_submission();
        let id = queue(&store, account, blob);
        let job = store.outgoing(id).unwrap().unwrap();
        store
            .commit_outgoing(id, mailcore::SendState::Committing)
            .unwrap();
        let unwritten = mailsmtp::Error::Unsendable {
            reason: "envoi réussi, écriture impossible".to_owned(),
        };
        assert!(!super::settled(&store, &job, 2_000, Err(unwritten)));
        let line = store.outgoing(id).unwrap().unwrap();
        assert_eq!(line.state, mailcore::SendState::Committing);
        assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());
    }

    #[test]
    fn a_departure_that_cannot_be_written_is_neither_sent_again_nor_told_with_a_path() {
        // Le test précédent, par la vraie remise : le serveur a pris le message, et `sent` ne s'écrit
        // jamais. L'arrêt est déjà demandé, donc l'attente est la courte — vingt vraies secondes.
        let (_dir, root, store, account, blob) = without_submission();
        let base = root.join("index.sqlite");
        let shown = base.as_str().replace('\'', "''");
        rusqlite::Connection::open(&base)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER plein BEFORE UPDATE ON outbox WHEN NEW.state = 'sent'
                 BEGIN SELECT RAISE(ABORT, 'disque plein : {shown}'); END;"
            ))
            .unwrap();
        let id = queue(&store, account, blob);
        let job = store.outgoing(id).unwrap().unwrap();
        // La panne est posée, et sa cause porte bien le chemin qu'on cherche ensuite.
        let cause = store
            .record_attempt(id, mailcore::SendState::Sent, 2_000, None, None, false)
            .unwrap_err();
        assert!(cause.to_string().contains(root.as_str()), "{cause}");

        let outcome = super::deliver_one_until(&store, &mut Accepting, &job, 2_000, &|| true);
        let said = outcome.as_ref().unwrap_err().to_string();
        assert!(said.contains("envoi réussi"), "{said}");
        assert!(!said.contains(root.as_str()), "{said}");
        assert!(!super::settled(&store, &job, 2_000, outcome));

        // Ni le lot suivant, ni une lecture d'avant ne le reprennent, ni une annulation ne le rend.
        assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());
        let again = super::deliver_one_until(&store, &mut Never, &job, i64::MAX, &|| true);
        assert_eq!(again.unwrap(), super::Outcome::NoLongerDue);
        assert_eq!(
            store.recall_outgoing(id, 3_000).unwrap(),
            mailcore::Recalled::TooLate
        );
        assert!(store.drafts().unwrap().is_empty());
        let line = store.outgoing(id).unwrap().unwrap();
        assert_eq!(line.state, mailcore::SendState::Committing);
        let kept = line.last_error.unwrap_or_default();
        assert!(!kept.contains(root.as_str()), "{kept}");
    }

    #[test]
    fn the_clock_is_read_again_for_each_message_of_a_batch() {
        // Un lot dure le temps de ses transferts. À l'heure du début du lot, un jeton d'une heure
        // paraissait encore bon une heure plus tard.
        let (_dir, _root, store, account, blob) = without_submission();
        let ids = [0; 3].map(|_| queue(&store, account, blob));
        let at = std::cell::Cell::new(10_000);
        let clock = || {
            at.set(at.get() + 600);
            at.get()
        };
        assert!(super::round(&store, &AtomicBool::new(false), &clock, &super::deliver).is_empty());
        let held = ids.map(|id| store.outgoing(id).unwrap().unwrap().retry_after.unwrap());
        assert_eq!(held[1] - held[0], 600, "{held:?}");
        assert_eq!(held[2] - held[1], 600, "{held:?}");
    }
}
