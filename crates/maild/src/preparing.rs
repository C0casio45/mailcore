//! Les envois acceptés dont le contenu s'écrit encore.
//!
//! Le contenu s'écrit sans le verrou de la boîte, et l'envoi va au bout même si le client est parti.
//! Sur un disque saturé, la file se lisait alors **vide** pendant des secondes, puis le message y
//! apparaissait : qui avait suivi « regardez la boîte d'envoi avant de renvoyer » l'envoyait deux fois.
//!
//! **En mémoire, jamais dans la file** : une ligne y décide de ce qui part. Si le service s'arrête ici,
//! rien n'est en file et rien ne partira.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use mailapi::dispatch::SendParams;
use mailapi::dto::{Outgoing, PREPARING};

/// Ce que l'écran dit d'une telle ligne, et ce qu'une application d'avant montre aussi. **Aucune
/// promesse** : l'envoi peut encore être refusé, et la ligne s'en irait sans rien laisser en file.
const SAID: &str = "Ce message s'enregistre avant d'entrer dans la file. S'il est accepté, il \
                    apparaîtra ici en file. Attendez avant de le renvoyer.";

/// La liste, partagée par toutes les copies de l'API.
#[derive(Debug, Clone, Default)]
pub struct Preparing {
    lines: Arc<Mutex<Vec<Outgoing>>>,
    /// Le compteur de la boîte, qui réveille les clients : rien de ceci ne s'écrit dans SQLite.
    moved: Arc<AtomicU64>,
}

impl Preparing {
    /// `moved` : `mailcore::Mailbox::outside_changes`.
    pub fn new(moved: Arc<AtomicU64>) -> Self {
        Self {
            lines: Arc::default(),
            moved,
        }
    }

    /// Montre cet envoi jusqu'à ce que la garde tombe.
    pub fn begin(&self, params: &SendParams, now: i64) -> Guard {
        let mut lines = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        // Négatif : il ne désigne aucune ligne de la file, et deux envois ne se confondent pas.
        let id = lines.iter().map(|it| it.id).min().unwrap_or(0).min(0) - 1;
        let to = [&params.to, &params.cc, &params.bcc];
        let subject = params.subject.trim();
        lines.push(Outgoing {
            id,
            account: params.account,
            sender: String::new(),
            recipients: to
                .into_iter()
                .flatten()
                .map(|it| mailcore::addresses::one(it).1)
                .collect(),
            state: PREPARING.to_owned(),
            doubtful: false,
            in_flight: false,
            attempts: 0,
            queued_at: now,
            last_error: Some(SAID.to_owned()),
            resendable: false,
            subject: (!subject.is_empty()).then(|| subject.to_owned()),
            server_reply: None,
        });
        self.moved.fetch_add(1, Ordering::SeqCst);
        Guard {
            all: self.clone(),
            id,
        }
    }

    /// Les envois qui s'écrivent, du plus ancien au plus récent.
    pub fn lines(&self) -> Vec<Outgoing> {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Un envoi montré. Lâchée, il ne l'est plus : sa ligne est écrite, ou il est refusé.
#[derive(Debug)]
pub struct Guard {
    all: Preparing,
    id: i64,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.all
            .lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|it| it.id != self.id);
        self.all.moved.fetch_add(1, Ordering::SeqCst);
    }
}
