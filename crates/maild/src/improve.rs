//! Le fil qui construit l'index tolérant à côté de l'ancien.
//!
//! Il n'est **pas** dans la file des tâches : le travail se compte en minutes, et une moisson
//! attendrait derrière. Il cède la place entre deux messages dès qu'une tâche est en file, et n'y
//! met lui-même que la fin, qui est courte — voir [`mailcore::index::upgrade`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use mailcore::index::upgrade::{Pace, Pass, advance, free_space, wanted};
use mailcore::{Mailbox, Progress, Store};

use crate::jobs::{Activity, Jobs, Kind, State};

/// L'attente avant de recommencer après un échec, ou pendant qu'un autre programme construit.
const AGAIN: Duration = Duration::from_secs(60);

/// Les échecs de suite au bout desquels on attend le prochain démarrage.
const FAILURES: u32 = 5;

/// Le fil, tenu par l'API comme le facteur : le lâcher l'arrête.
pub struct Improver {
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Improver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Improver")
            .field("running", &self.is_running())
            .finish_non_exhaustive()
    }
}

/// Ce qu'un essai regarde de la passe : ce qui est fait, et si l'arrêt est demandé.
#[cfg(test)]
pub(crate) type Watch = Box<dyn Fn(u64, &AtomicBool) + Send>;

/// Ce dont le fil a besoin.
struct Work {
    root: Utf8PathBuf,
    // Faible : ce fil ne garde pas ouverte une boîte que plus personne ne sert.
    mailbox: Weak<Mutex<Mailbox>>,
    jobs: Jobs,
    activity: Activity,
    stop: Arc<AtomicBool>,
    /// Appelé avant chaque message, avec le nombre de ceux qui sont faits : un essai y retient la passe.
    #[cfg(test)]
    watch: Option<Watch>,
}

impl Improver {
    /// Démarre le fil, qui ne regarde rien avant `delay`. Un store dont l'index est en service n'y
    /// laisse rien.
    pub(crate) fn start(
        root: &Utf8Path,
        mailbox: &Arc<Mutex<Mailbox>>,
        jobs: Jobs,
        activity: Activity,
        delay: Duration,
    ) -> Self {
        Self::launch(
            Work {
                root: root.to_owned(),
                mailbox: Arc::downgrade(mailbox),
                jobs,
                activity,
                stop: Arc::default(),
                #[cfg(test)]
                watch: None,
            },
            delay,
        )
    }

    /// [`Self::start`] sans délai, sous les yeux d'un essai.
    #[cfg(test)]
    pub(crate) fn start_watched(
        root: &Utf8Path,
        mailbox: &Arc<Mutex<Mailbox>>,
        jobs: Jobs,
        activity: Activity,
        watch: Watch,
    ) -> Self {
        Self::launch(
            Work {
                root: root.to_owned(),
                mailbox: Arc::downgrade(mailbox),
                jobs,
                activity,
                stop: Arc::default(),
                watch: Some(watch),
            },
            Duration::ZERO,
        )
    }

    fn launch(work: Work, delay: Duration) -> Self {
        let stop = Arc::clone(&work.stop);
        let spawned = std::thread::Builder::new()
            .name("mailcore-index-forme".to_owned())
            .spawn(move || {
                if work.rest(delay) {
                    work.run();
                }
            });
        let handle = match spawned {
            Ok(handle) => Some(handle),
            Err(error) => {
                tracing::warn!(%error, "index laissé à son ancienne forme jusqu'au prochain démarrage");
                None
            }
        };
        Self {
            stop,
            handle: Mutex::new(handle),
        }
    }

    /// Demande l'arrêt, sans attendre.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Arrête le fil et l'attend : le message en cours, puis la validation de ce qui est fait.
    pub fn stop(&self) {
        self.halt();
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle
            && handle.join().is_err()
        {
            tracing::warn!("le fil de l'index s'est arrêté sur une panique");
        }
    }

    /// Vrai si le fil tourne encore.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }
}

impl Drop for Improver {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Work {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Attend `delay`, ou l'arrêt : rend faux dans ce cas.
    fn rest(&self, delay: Duration) -> bool {
        let until = Instant::now() + delay;
        while !self.stopped() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
        false
    }

    fn run(&self) {
        let mut failures = 0;
        while !self.stopped() {
            match self.round() {
                Ok(true) => return self.settle(),
                Ok(false) => {}
                Err(error) => {
                    failures += 1;
                    tracing::warn!(%error, failures, "index tolérant pas encore construit : l'ancien répond");
                    if failures == FAILURES {
                        return self.give_up();
                    }
                }
            }
            self.rest(AGAIN);
        }
    }

    /// Un essai. Rend vrai s'il n'y a plus rien à faire, ou rien à espérer.
    fn round(&self) -> Result<bool, String> {
        let store = Store::open(&self.root).map_err(|error| error.to_string())?;
        if !wanted(&store).map_err(|error| error.to_string())? {
            return Ok(true);
        }
        let progress = Progress::new();
        let pace = Pace {
            busy: &|| self.activity.jobs() > 0,
            stop: &|| {
                #[cfg(test)]
                if let Some(watch) = &self.watch {
                    watch(progress.done(), &self.stop);
                }
                self.stopped()
            },
            free: &free_space,
        };
        match advance(&store, &progress, &pace).map_err(|error| error.to_string())? {
            Pass::Ready => self.finish(&store),
            Pass::Interrupted | Pass::Busy => Ok(false),
            Pass::NoRoom { needed, free } => {
                tracing::warn!(
                    needed,
                    free,
                    "pas assez de place pour l'index tolérant : l'ancien reste en service"
                );
                self.give_up();
                Ok(true)
            }
        }
    }

    /// Met la fin en file et l'attend. Rend faux si trop de courrier est arrivé entre-temps.
    fn finish(&self, store: &Store) -> Result<bool, String> {
        let id = self
            .jobs
            .enqueue(Kind::Upgrade)
            .map_err(|error| error.to_string())?;
        while self.rest(Duration::from_millis(100)) {
            let state = self
                .jobs
                .list()
                .iter()
                .find(|job| job.id == id)
                .map(|job| job.state);
            match state {
                Some(State::Queued | State::Running) => {}
                Some(State::Done) | None => return Ok(!mailcore::index::pending(store)),
                Some(State::Cancelled | State::Failed) => {
                    return Err("la mise en service n'a pas abouti".to_owned());
                }
            }
        }
        Ok(false)
    }

    /// L'index est en service. S'il l'a été par un autre programme, la boîte lit encore l'ancien.
    fn settle(&self) {
        if let Some(mailbox) = self.mailbox.upgrade() {
            let mut mailbox = mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if mailbox.search_upgrading() && !mailcore::index::pending(mailbox.store()) {
                mailbox.reload_search();
            }
        }
    }

    /// Ne plus annoncer une amélioration qui ne viendra pas cette fois-ci.
    fn give_up(&self) {
        if let Some(mailbox) = self.mailbox.upgrade() {
            mailbox
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .give_up_upgrade();
        }
    }
}
