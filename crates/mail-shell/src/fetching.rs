//! Aller chercher les octets d'une pièce jointe reçue, **sans que rien d'autre n'attende**.
//!
//! ## Des fils à part, dans les deux modes
//!
//! Le fil du service sert ses demandes une à une : une pièce de 100 Mo y ferait attendre chaque
//! ouverture de message et chaque recherche. En distant, elle voyage donc sur sa propre connexion ;
//! en embarqué, `Api::read_part` ne tient la boîte que le temps d'ouvrir un fichier.
//!
//! **Deux fils au plus**, démarrés à la demande et rendus quand la file est vide : une pièce tient
//! en mémoire, et dix clics n'en font pas dix. Une demande identique à une demande en cours est
//! ignorée — un double-clic n'enregistre pas deux fichiers.
//!
//! ## La réponse a son propre canal
//!
//! [`Fetched`] porte le message et le rang de la demande : la fenêtre qui l'a faite s'y reconnaît,
//! et une réponse en retard ne s'affiche pas dans le message suivant. L'interface la lit par
//! `Worker::fetched`, à côté de `Worker::drain`.
//!
//! Le travail coûteux — classer, décoder un texte, écrire le fichier — est fait ici, pas dans le
//! dessin.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::pieces::{self, Class, Kind, Saved, TextPreview};

/// Combien de pièces voyagent en même temps.
const LANES: usize = 2;

/// Les octets d'une pièce. Partagés, donc bon marché à cloner.
#[derive(Clone, PartialEq, Eq)]
pub struct PartBytes(pub Arc<Vec<u8>>);

impl std::fmt::Debug for PartBytes {
    /// La taille, jamais le contenu : c'est du courrier, et un `Debug` finit dans un journal.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PartBytes({} octets)", self.0.len())
    }
}

/// Une demande.
///
/// `part` est le rang dans `dto::Message::attachments`, à partir de zéro ; `name` le nom déclaré,
/// **tel que reçu** : il est assaini ici.
#[derive(Clone)]
pub enum Order {
    /// Lire une pièce pour la montrer.
    Preview {
        id: i64,
        part: usize,
        name: Option<String>,
    },
    /// L'écrire dans Téléchargements. `known` : les octets que l'aperçu a déjà, pour ne pas les
    /// redemander au démon.
    Save {
        id: i64,
        part: usize,
        name: Option<String>,
        known: Option<PartBytes>,
    },
}

impl std::fmt::Debug for Order {
    /// Sans le nom : il est de l'expéditeur, et dit ce que l'utilisateur lit.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Order({:?})", self.key())
    }
}

/// Ce qui distingue deux demandes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Preview(i64, usize),
    Save(i64, usize),
}

impl Order {
    const fn key(&self) -> Key {
        match self {
            Self::Preview { id, part, .. } => Key::Preview(*id, *part),
            Self::Save { id, part, .. } => Key::Save(*id, *part),
        }
    }
}

impl Key {
    /// Le message et le rang.
    const fn target(self) -> (i64, usize) {
        match self {
            Self::Preview(id, part) | Self::Save(id, part) => (id, part),
        }
    }
}

/// Une pièce lue, jugée, et prête à montrer.
#[derive(Debug, Clone)]
pub struct Piece {
    pub bytes: PartBytes,
    pub class: Class,
    /// Posé quand [`Class::kind`] est du texte.
    pub text: Option<TextPreview>,
}

/// La réponse à une demande.
#[derive(Debug)]
pub struct Fetched {
    pub id: i64,
    pub part: usize,
    pub outcome: Outcome,
}

/// Ce qu'une demande a donné.
#[derive(Debug)]
pub enum Outcome {
    Read(Box<Piece>),
    Saved(Saved),
    Failed {
        reason: Reason,
        /// Vrai si c'est l'enregistrement qui a échoué, faux si c'est l'aperçu.
        saving: bool,
        /// La phrase à montrer.
        message: String,
    },
}

/// Pourquoi une pièce n'est pas là.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// L'utilisateur a renoncé : rien à montrer.
    Cancelled,
    /// Le message ou la pièce n'existe plus.
    Missing,
    /// Au-delà de `mailapi::MAX_ATTACHMENT`.
    TooLarge,
    /// **Le démon est plus ancien que cette coquille.** Pas une panne : tout le reste marche.
    Outdated,
    /// Le transport a échoué, ou n'avance plus : réessayer a un sens.
    Unreachable,
    /// Le reste : store illisible, disque plein, réponse incohérente.
    Refused,
}

/// D'où viennent les octets.
#[derive(Clone)]
pub enum Origin {
    Embedded(maild::api::jsonrpc::Api),
    Remote { host: String, token: String },
}

/// Un échec, avant qu'on sache s'il est celui d'un aperçu ou d'un enregistrement.
type Failure = (Reason, String);

impl Origin {
    fn fetch(&self, id: i64, part: usize, cancelled: &AtomicBool) -> Result<Vec<u8>, Failure> {
        match self {
            Self::Embedded(api) => {
                use maild::api::jsonrpc::PartError;
                api.read_part(id, part).map_err(|source| {
                    let reason = match source {
                        PartError::Missing => Reason::Missing,
                        PartError::TooLarge => Reason::TooLarge,
                        PartError::Store => Reason::Refused,
                    };
                    (reason, source.to_string())
                })
            }
            Self::Remote { host, token } => {
                use mailapi::client::{Client, Error, Patience};
                Client::connect(host, token)
                    .and_then(|client| client.download(id, part, Patience::default(), cancelled))
                    .map_err(|source| {
                        let reason = match source {
                            Error::Cancelled => Reason::Cancelled,
                            Error::MissingPart => Reason::Missing,
                            Error::PartTooLarge => Reason::TooLarge,
                            Error::Outdated => Reason::Outdated,
                            Error::Unreachable { .. }
                            | Error::Io(_)
                            | Error::TooSlow
                            | Error::Incomplete => Reason::Unreachable,
                            _ => Reason::Refused,
                        };
                        (reason, source.to_string())
                    })
            }
        }
    }
}

/// Une demande en file ou en cours.
struct Ticket {
    number: u64,
    order: Order,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Ticket>,
    /// Ce qui est en train d'être servi. Chaque fil retire le sien par son numéro.
    running: Vec<Ticket>,
    lanes: usize,
    next: u64,
}

struct Shared {
    origin: Origin,
    downloads: Box<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    outbox: Sender<Fetched>,
    wake: Box<dyn Fn() + Send + Sync>,
    queue: Mutex<Queue>,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn answer(&self, key: Key, outcome: Outcome) {
        let (id, part) = key.target();
        let _ = self.outbox.send(Fetched { id, part, outcome });
        (self.wake)();
    }

    fn fail(&self, key: Key, (reason, message): Failure) {
        let saving = matches!(key, Key::Save(..));
        self.answer(
            key,
            Outcome::Failed {
                reason,
                saving,
                message,
            },
        );
    }

    fn serve(&self, order: &Order, cancelled: &AtomicBool) -> Result<Outcome, Failure> {
        // Une lecture embarquée ne s'interrompt pas en route, mais rien n'est fait après coup.
        let wanted = |bytes: PartBytes| {
            if cancelled.load(Ordering::Relaxed) {
                Err(given_up())
            } else {
                Ok(bytes)
            }
        };
        let fetch = |id, part| {
            let bytes = self.origin.fetch(id, part, cancelled)?;
            wanted(PartBytes(Arc::new(bytes)))
        };
        match order {
            Order::Preview { id, part, name } => {
                let bytes = fetch(*id, *part)?;
                let name = name.as_deref();
                let class = pieces::classify(name, &bytes.0);
                let text = matches!(class.kind, Kind::Text { .. })
                    .then(|| pieces::text_preview(name, &bytes.0))
                    .flatten();
                Ok(Outcome::Read(Box::new(Piece { bytes, class, text })))
            }
            Order::Save {
                id,
                part,
                name,
                known,
            } => {
                let bytes = match known {
                    Some(known) => wanted(known.clone())?,
                    None => fetch(*id, *part)?,
                };
                self.save(name.as_deref(), &bytes)
            }
        }
    }

    fn save(&self, name: Option<&str>, bytes: &PartBytes) -> Result<Outcome, Failure> {
        let dir = (self.downloads)().ok_or_else(|| {
            (
                Reason::Refused,
                "le dossier Téléchargements est introuvable".to_owned(),
            )
        })?;
        pieces::save(&dir, name, &bytes.0)
            .map(Outcome::Saved)
            .map_err(|source| {
                (
                    Reason::Refused,
                    format!("la pièce jointe n'a pas pu être enregistrée : {source}"),
                )
            })
    }

    /// Le corps d'un fil : la file jusqu'à ce qu'elle soit vide.
    fn run(&self) {
        loop {
            let (number, order, cancelled) = {
                let mut queue = self.queue();
                let Some(ticket) = queue.waiting.pop_front() else {
                    // Sous le même verrou que `ask` : une demande arrivée après ce constat verra
                    // un fil de moins, et en démarrera un.
                    queue.lanes -= 1;
                    return;
                };
                let taken = (
                    ticket.number,
                    ticket.order.clone(),
                    Arc::clone(&ticket.cancelled),
                );
                queue.running.push(ticket);
                taken
            };
            // Un analyseur qui paniquerait sur un message hostile laisserait sinon une fenêtre
            // attendre pour toujours, et un fil compté qui n'existe plus.
            let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.serve(&order, &cancelled)
            }))
            .unwrap_or_else(|_| {
                Err((
                    Reason::Refused,
                    "cette pièce jointe n'a pas pu être lue".to_owned(),
                ))
            });
            // Retirée avant de répondre : qui reçoit la réponse peut redemander aussitôt.
            self.queue().running.retain(|it| it.number != number);
            match served {
                Ok(outcome) => self.answer(order.key(), outcome),
                Err(failure) => self.fail(order.key(), failure),
            }
        }
    }
}

fn given_up() -> Failure {
    (Reason::Cancelled, "téléchargement annulé".to_owned())
}

/// Les pièces en route. Tenu par le fil du service ; le lâcher annule tout.
pub struct Fetcher(Arc<Shared>);

impl Fetcher {
    /// `downloads` dit où enregistrer ; il est appelé à chaque enregistrement, jamais au démarrage.
    pub fn new(
        origin: Origin,
        outbox: Sender<Fetched>,
        downloads: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Shared {
            origin,
            downloads: Box::new(downloads),
            outbox,
            wake: Box::new(wake),
            queue: Mutex::default(),
        }))
    }

    /// Met une demande en file. Rend la main aussitôt ; la réponse arrive par le canal.
    pub fn ask(&self, order: Order) {
        let mut queue = self.0.queue();
        let key = order.key();
        let same = |it: &Ticket| it.order.key() == key && !it.cancelled.load(Ordering::Relaxed);
        if queue.waiting.iter().chain(&queue.running).any(same) {
            return;
        }
        queue.next += 1;
        let number = queue.next;
        queue.waiting.push_back(Ticket {
            number,
            order,
            cancelled: Arc::default(),
        });
        if queue.lanes >= LANES {
            return;
        }
        queue.lanes += 1;
        drop(queue);

        let shared = Arc::clone(&self.0);
        let spawned = std::thread::Builder::new()
            .name("mailcore-shell-piece".to_owned())
            .spawn(move || shared.run());
        if let Err(source) = spawned {
            tracing::error!(%source, "fil des pièces non démarré");
            let mut queue = self.0.queue();
            queue.lanes -= 1;
            // Un autre fil la prendra s'il y en a un ; sinon elle attendrait pour toujours.
            let stranded = if queue.lanes == 0 {
                std::mem::take(&mut queue.waiting)
            } else {
                VecDeque::new()
            };
            drop(queue);
            for ticket in stranded {
                self.0.fail(
                    ticket.order.key(),
                    (
                        Reason::Refused,
                        "le système refuse un fil de plus".to_owned(),
                    ),
                );
            }
        }
    }

    /// Renonce à une pièce, aperçu et enregistrement compris. Chaque demande arrêtée répond
    /// [`Reason::Cancelled`].
    pub fn cancel(&self, id: i64, part: usize) {
        let mut queue = self.0.queue();
        let ours = |it: &Ticket| it.order.key().target() == (id, part);
        for ticket in queue.running.iter().filter(|it| ours(it)) {
            ticket.cancelled.store(true, Ordering::Relaxed);
        }
        let (stopped, kept) = std::mem::take(&mut queue.waiting)
            .into_iter()
            .partition::<VecDeque<_>, _>(ours);
        queue.waiting = kept;
        drop(queue);
        for ticket in stopped {
            self.0.fail(ticket.order.key(), given_up());
        }
    }
}

impl Drop for Fetcher {
    fn drop(&mut self) {
        let mut queue = self.0.queue();
        queue.waiting.clear();
        for ticket in &queue.running {
            ticket.cancelled.store(true, Ordering::Relaxed);
        }
    }
}

/// Le dossier Téléchargements de l'utilisateur, là où le système le place.
pub fn downloads_dir() -> Option<PathBuf> {
    directories::UserDirs::new()?
        .download_dir()
        .map(std::path::Path::to_path_buf)
}
