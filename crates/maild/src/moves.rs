//! Le berger des déplacements : à la fin du délai d'annulation, demander la synchronisation qui pousse.
//!
//! Un geste écrit sa ligne tout de suite, retenue dix secondes (`mailcore::store::filing`). La
//! poussée est faite par une synchronisation, et c'est ce fil qui la demande à l'heure dite : sans
//! lui, la ligne attendrait la prochaine — jusqu'à vingt-quatre minutes.
//!
//! Il ne pousse rien et ne décide rien : la retenue est **dans la ligne**. Trop tôt, une
//! synchronisation ne verrait pas la ligne ; pas du tout, la suivante la prendrait.
//!
//! ## Une synchronisation par rafale
//!
//! Dix messages archivés un par un donnent dix échéances. Tant que la suivante tombe dans les
//! [`GAP`] secondes, on attend — sans dépasser [`BURST`] secondes après la première.
//!
//! ## Une fois par échéance
//!
//! Un fournisseur injoignable laisse la ligne en file. La redemander en boucle le martèlerait :
//! chaque échéance ne demande qu'une synchronisation, et la suite est l'affaire de la
//! synchronisation périodique.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use camino::Utf8Path;
use mailcore::{AccountId, Store};

use crate::outbox::sleep_unless_woken;

/// Le filet, pour les lignes qu'un autre processus a écrites sans pouvoir réveiller ce fil.
const TICK: Duration = Duration::from_secs(30);
/// Les heures sont en secondes entières : se réveiller pile dessus lirait parfois la précédente.
const AFTER_DUE: Duration = Duration::from_millis(20);
/// Deux échéances aussi proches partent ensemble.
const GAP: i64 = 3;
/// Le plus longtemps que la première échéance d'une rafale attend.
const BURST: i64 = 30;

/// Les échéances qui n'ont pas encore demandé leur synchronisation, par compte.
type Armed = BTreeMap<i64, BTreeSet<i64>>;

/// Le fil qui demande la synchronisation à l'heure des gestes.
pub struct Shepherd {
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for Shepherd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shepherd")
            .field("en_vie", &self.running())
            .finish()
    }
}

impl Shepherd {
    /// Démarre le berger. `on_due` est appelée quand un compte a des gestes échus ; elle met une
    /// synchronisation en file. Le store s'ouvre dans le fil, pas sur le chemin du démarrage.
    #[must_use]
    pub fn start(store: &Utf8Path, on_due: impl Fn(AccountId) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let root = store.to_owned();
        let (thread_stop, thread_wake) = (Arc::clone(&stop), Arc::clone(&wake));
        let handle = std::thread::Builder::new()
            .name("mailcore-berger".to_owned())
            .spawn(move || run(&root, &thread_stop, &thread_wake, &on_due))
            .map_err(|source| {
                tracing::error!(%source, "berger non démarré : les gestes attendront la synchronisation périodique");
            })
            .ok();
        Self {
            stop,
            wake,
            handle: Mutex::new(handle),
        }
    }

    /// Vrai si le fil tourne.
    #[must_use]
    pub fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
            && self
                .handle
                .lock()
                .is_ok_and(|it| it.as_ref().is_some_and(|it| !it.is_finished()))
    }

    /// Un geste vient d'être écrit : relire les échéances.
    pub fn nudge(&self) {
        let (posted, condvar) = &*self.wake;
        if let Ok(mut posted) = posted.lock() {
            *posted = true;
        }
        condvar.notify_all();
    }

    /// Demande l'arrêt sans attendre.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.nudge();
    }

    /// Demande l'arrêt et attend le fil. Les gestes en file partiront au prochain démarrage.
    pub fn stop(&self) {
        self.halt();
        let handle = self.handle.lock().ok().and_then(|mut it| it.take());
        if let Some(handle) = handle {
            drop(handle.join());
        }
    }
}

impl Drop for Shepherd {
    fn drop(&mut self) {
        self.halt();
    }
}

fn run(
    root: &Utf8Path,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    on_due: &dyn Fn(AccountId),
) {
    // **Redemandé tant qu'il ne s'ouvre pas**, comme le facteur : une panne d'une seconde ici faisait
    // attendre tous les gestes, jusqu'au redémarrage.
    let mut said = false;
    let store = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match Store::open(root) {
            Ok(store) => break store,
            Err(source) => {
                if !std::mem::replace(&mut said, true) {
                    tracing::error!(%source, "store illisible : le berger réessaie à chaque tic");
                }
                sleep_unless_woken(stop, wake, TICK);
            }
        }
    };
    let mut armed = Armed::new();
    // Au premier passage, tout ce qui est en file compte : des gestes faits juste avant une
    // fermeture.
    let mut looked = i64::MIN;
    while !stop.load(Ordering::Relaxed) {
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let now = i64::try_from(since.as_secs()).unwrap_or(i64::MAX);
        // Une panique n'emporte pas le fil : plus aucun geste ne partirait à son heure.
        let read = catch_unwind(AssertUnwindSafe(|| match store.move_deadlines() {
            Ok(found) => {
                arm(&mut armed, &found, looked, now);
                looked = now;
            }
            Err(source) => tracing::warn!(%source, "file des déplacements illisible"),
        }));
        if read.is_err() {
            tracing::error!("panique du berger : il reprend au prochain tic");
            sleep_unless_woken(stop, wake, TICK);
            continue;
        }
        for account in fire(&mut armed, now) {
            // Compte par compte : celui qui panique ne prive pas les autres de leur synchronisation.
            if catch_unwind(AssertUnwindSafe(|| on_due(AccountId(account)))).is_err() {
                tracing::error!(
                    compte = account,
                    "panique en demandant la synchronisation : la périodique prendra les gestes"
                );
            }
        }
        let pause = next(&armed).map_or(TICK, |at| {
            Duration::from_secs(u64::try_from(at).unwrap_or(0))
                .saturating_sub(since)
                .saturating_add(AFTER_DUE)
                .min(TICK)
        });
        sleep_unless_woken(stop, wake, pause);
    }
}

/// Retient les échéances neuves — venues depuis le dernier regard, ou à venir — et oublie celles qui
/// ne sont plus en file : annulées, ou parties. **Fonction pure.**
///
/// Une échéance au-delà de la borne de la retenue est celle d'une horloge qui a reculé : la ligne est
/// déjà bonne à pousser, donc elle compte pour maintenant.
fn arm(armed: &mut Armed, found: &[(AccountId, i64)], looked: i64, now: i64) {
    let mut present: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for &(account, due) in found {
        let due = if due > now.saturating_add(60) {
            now
        } else {
            due
        };
        present.entry(account.0).or_default().insert(due);
    }
    armed.retain(|account, dues| {
        dues.retain(|due| present.get(account).is_some_and(|it| it.contains(due)));
        !dues.is_empty()
    });
    for (account, dues) in present {
        let new: Vec<i64> = dues.into_iter().filter(|due| *due > looked).collect();
        if !new.is_empty() {
            armed.entry(account).or_default().extend(new);
        }
    }
}

/// L'heure de la première rafale : sa dernière échéance. **Fonction pure.**
fn burst(dues: &BTreeSet<i64>) -> Option<i64> {
    let first = *dues.first()?;
    let mut last = first;
    for &due in dues {
        if due - last > GAP || due - first > BURST {
            break;
        }
        last = due;
    }
    Some(last)
}

/// Les comptes dont la rafale est échue, retirée de ce qui attend. **Fonction pure.**
fn fire(armed: &mut Armed, now: i64) -> Vec<i64> {
    let mut ready = Vec::new();
    armed.retain(|account, dues| {
        if burst(dues).is_some_and(|at| at <= now) {
            ready.push(*account);
            // Tout ce qui est échu part avec : la poussée prend les lignes de l'heure.
            dues.retain(|due| *due > now);
        }
        !dues.is_empty()
    });
    ready
}

/// La prochaine heure à attendre, tous comptes confondus.
fn next(armed: &Armed) -> Option<i64> {
    armed.values().filter_map(burst).min()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const A: AccountId = AccountId(1);
    const B: AccountId = AccountId(2);

    #[test]
    fn a_burst_of_gestures_asks_for_one_sync_after_the_last_and_never_waits_forever() {
        let mut armed = Armed::new();
        arm(
            &mut armed,
            &[(A, 110), (A, 112), (A, 114), (B, 120)],
            99,
            100,
        );
        assert_eq!(next(&armed), Some(114));
        assert!(fire(&mut armed, 113).is_empty(), "parti avant la fin");
        assert_eq!(fire(&mut armed, 114), [1]);
        assert!(fire(&mut armed, 119).is_empty(), "redemandé pour rien");
        assert_eq!(fire(&mut armed, 120), [2]);
        assert!(armed.is_empty());

        // Un geste toutes les deux secondes, sans fin : la première rafale part au bout de trente.
        let endless: Vec<_> = (0..100).map(|it| (A, 200 + 2 * it)).collect();
        arm(&mut armed, &endless, 120, 390);
        assert_eq!(next(&armed), Some(200 + BURST));
    }

    #[test]
    fn a_cancelled_gesture_asks_for_nothing_and_a_stuck_one_only_once() {
        let mut armed = Armed::new();
        arm(&mut armed, &[(A, 110)], 99, 100);
        arm(&mut armed, &[], 100, 105);
        assert!(
            fire(&mut armed, 111).is_empty(),
            "un geste annulé a demandé"
        );

        arm(&mut armed, &[(A, 120)], 105, 111);
        assert_eq!(fire(&mut armed, 120), [1]);
        // Toujours en file, fournisseur injoignable : rien de plus, au fil des regards.
        for now in 121..200 {
            arm(&mut armed, &[(A, 120)], now - 1, now);
            assert!(fire(&mut armed, now).is_empty(), "martelé à {now}");
        }
    }

    #[test]
    fn what_was_left_in_the_queue_leaves_at_start_and_a_wild_hour_does_not_block() {
        let mut armed = Armed::new();
        arm(&mut armed, &[(A, 50)], i64::MIN, 1_000);
        assert_eq!(fire(&mut armed, 1_000), [1]);
        arm(&mut armed, &[(B, 90_000)], 1_000, 1_001);
        assert_eq!(fire(&mut armed, 1_001), [2]);
    }

    #[test]
    fn the_thread_asks_at_the_hour_and_not_before() {
        use mailcore::store::filing::{Origin, Role, Target};
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        let (account, message) = world(&store);
        let (told, asked) = std::sync::mpsc::channel();
        let shepherd = Shepherd::start(&root, move |account| told.send(account).unwrap());

        let clock = || {
            i64::try_from(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            )
            .unwrap()
        };
        let items = [(message, Origin::Inboxes)];
        let to = Target::Role(Role::Trash);
        // Annulé : rien n'est demandé. La retenue est courte, le test l'attend vraiment.
        let filed = store.file_messages(&items, &to, clock(), 2).unwrap();
        shepherd.nudge();
        store.undo_moves(&filed.receipt, clock()).unwrap();
        shepherd.nudge();
        assert!(asked.recv_timeout(Duration::from_secs(4)).is_err());

        let written = clock();
        store.file_messages(&items, &to, written, 2).unwrap();
        shepherd.nudge();
        assert_eq!(
            asked.recv_timeout(Duration::from_secs(300)).unwrap(),
            account
        );
        assert!(clock() >= written + 2, "demandé pendant la retenue");

        assert!(shepherd.running());
        shepherd.stop();
        assert!(!shepherd.running());
    }

    /// Il renonçait au premier refus : les gestes attendaient alors la synchronisation périodique
    /// jusqu'au redémarrage.
    #[test]
    fn a_store_that_does_not_open_at_first_is_asked_again() {
        use mailcore::store::filing::{Origin, Role, Target};
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().join("store");
        std::fs::write(&root, b"").unwrap();
        let (told, asked) = std::sync::mpsc::channel();
        let shepherd = Shepherd::start(&root, move |account| told.send(account).unwrap());

        // Un réveil **consommé** dit que l'ouverture a échoué et que le fil attend : réparer plus tôt
        // laisserait la première ouverture réussir, et le test ne montrerait rien.
        shepherd.nudge();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while *shepherd.wake.0.lock().unwrap() {
            assert!(std::time::Instant::now() < deadline, "le berger a renoncé");
            std::thread::sleep(Duration::from_millis(5));
        }

        std::fs::remove_file(&root).unwrap();
        let store = Store::open(&root).unwrap();
        let (account, message) = world(&store);
        let items = [(message, Origin::Inboxes)];
        let to = Target::Role(Role::Trash);
        store.file_messages(&items, &to, 1_000, 0).unwrap();
        shepherd.nudge();
        assert_eq!(asked.recv_timeout(Duration::from_secs(60)), Ok(account));
        shepherd.stop();
    }

    #[test]
    fn a_panic_does_not_take_the_thread_away() {
        use mailcore::store::filing::{Origin, Role, Target};
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let store = Store::open(&root).unwrap();
        let (_, message) = world(&store);
        let items = [(message, Origin::Inboxes)];
        let to = Target::Role(Role::Trash);
        let filed = store.file_messages(&items, &to, 1_000, 0).unwrap();
        let (told, asked) = std::sync::mpsc::channel();
        let first = AtomicBool::new(true);
        let shepherd = Shepherd::start(&root, move |account| {
            told.send(account).unwrap();
            assert!(!first.swap(false, Ordering::Relaxed), "panique voulue");
        });
        let patience = Duration::from_secs(60);
        asked.recv_timeout(patience).unwrap();

        // Le geste suivant est demandé quand même.
        store.undo_moves(&filed.receipt, 1_001).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let now = i64::try_from(now.as_secs()).unwrap();
        store.file_messages(&items, &to, now, 2).unwrap();
        shepherd.nudge();
        assert!(asked.recv_timeout(patience).is_ok(), "le berger est mort");
        shepherd.stop();
    }

    /// Une boîte de réception, une corbeille, un message.
    fn world(store: &Store) -> (AccountId, mailcore::MessageId) {
        use mailcore::store::write::NewMessage;
        use mailcore::{BlobHash, FolderKind, MessageFlags, RemoteCopy, SyncState};
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "a").unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let trash = writer
            .upsert_folder(account, "Trash", FolderKind::Trash)
            .unwrap();
        for folder in [inbox, trash] {
            writer
                .set_sync_state(
                    folder,
                    &SyncState {
                        remote_name: b"x".to_vec(),
                        uidvalidity: Some(7),
                        ..SyncState::default()
                    },
                )
                .unwrap();
        }
        let (message, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(b"un"),
                rfc822_id: None,
                date: 1,
                from_addr: "a@b.c",
                from_name: None,
                subject: "un",
                size: 2,
                has_attachments: false,
            })
            .unwrap();
        writer
            .insert_ref(message, inbox, 1, MessageFlags::empty())
            .unwrap();
        writer
            .record_copy(&RemoteCopy {
                folder: inbox,
                uid: 1,
                message,
                flags: MessageFlags::empty(),
                modseq: None,
            })
            .unwrap();
        writer.commit().unwrap();
        (account, message)
    }
}
