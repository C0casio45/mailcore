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
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::pieces::{
    self, Class, InlineWanted, Kind, MAX_INLINE, MAX_INLINE_BYTES, Saved, TextPreview,
};

/// Combien de lectures sont servies en même temps.
const LANES: usize = 2;

/// Les enregistrements ont leur fil, un seul, et s'y suivent dans l'ordre demandé. Windows peut
/// retenir une écriture vingt secondes (`pieces::mark_from_internet`) : elle ne retient alors que
/// les enregistrements d'après, jamais un aperçu.
const SAVE_LANES: usize = 1;

/// Combien d'enregistrements peuvent attendre leur tour. Au-delà, le refus est dit.
const MAX_SAVES: usize = 256;

/// Les octets déjà lus que la file garde. Au-delà, un enregistrement relit sa pièce à son tour :
/// des dizaines de pièces lourdes en attente n'occupent pas des gigaoctets.
const HELD_BYTES: usize = mailapi::MAX_ATTACHMENT as usize;

/// Combien d'images embarquées d'un même message voyagent en même temps, en distant.
const INLINE_LANES: usize = 3;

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
    /// Lire les images embarquées d'un message, celles que `pieces::inline_wanted` a trouvées.
    ///
    /// Une seule réponse, bornée à [`MAX_INLINE`] pièces et [`MAX_INLINE_BYTES`] octets.
    Inline { id: i64, wanted: Vec<InlineWanted> },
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
    Inline(i64),
}

impl Order {
    const fn key(&self) -> Key {
        match self {
            Self::Preview { id, part, .. } => Key::Preview(*id, *part),
            Self::Save { id, part, .. } => Key::Save(*id, *part),
            Self::Inline { id, .. } => Key::Inline(*id),
        }
    }

    const fn way(&self) -> Way {
        match self {
            Self::Save { .. } => Way::Save,
            Self::Preview { .. } | Self::Inline { .. } => Way::Read,
        }
    }
}

impl Key {
    /// Le message, et le rang s'il s'agit d'une seule pièce.
    const fn target(self) -> (i64, Option<usize>) {
        match self {
            Self::Preview(id, part) | Self::Save(id, part) => (id, Some(part)),
            Self::Inline(id) => (id, None),
        }
    }

    /// Vrai si renoncer à `part` — ou aux images du message, pour `None` — y renonce aussi.
    ///
    /// Une pièce lue seule ne s'arrête que nommée : elle sert peut-être un enregistrement, et seul
    /// `crate::parts` le sait.
    fn stops_with(self, id: i64, part: Option<usize>) -> bool {
        self.target() == (id, part)
    }
}

/// Une pièce lue, jugée, et prête à montrer.
#[derive(Debug, Clone)]
pub struct Piece {
    pub bytes: PartBytes,
    pub class: Class,
    /// Posé quand [`Class::kind`] est du texte.
    pub text: Option<TextPreview>,
    /// Un dessin SVG : il se montre comme une image.
    pub drawing: bool,
    /// Posé quand la pièce est une page web qui se met en page.
    pub page: Option<Box<pieces::WebPage>>,
}

/// Une image embarquée, prête pour le rendu.
#[derive(Debug, Clone)]
pub struct InlineImage {
    pub cid: String,
    /// Une image matricielle, vérifiée sur ses premiers octets — et pas décodée.
    pub bytes: PartBytes,
}

/// La réponse à une demande.
#[derive(Debug)]
pub struct Fetched {
    pub id: i64,
    /// Le rang demandé ; `None` pour les images embarquées.
    pub part: Option<usize>,
    pub outcome: Outcome,
}

/// Ce qu'une demande a donné.
#[derive(Debug, Clone)]
pub enum Outcome {
    Read(Box<Piece>),
    Saved(Saved),
    /// Les images embarquées, dans l'ordre demandé.
    Inline {
        images: Vec<InlineImage>,
        /// Combien manquent : absentes, trop lourdes, ou pas des images.
        missing: usize,
    },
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
    /// Une pièce d'au plus `limit` octets.
    fn fetch(
        &self,
        id: i64,
        part: usize,
        limit: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, Failure> {
        match self {
            Self::Embedded(api) => api.read_part(id, part).map_err(refused),
            Self::Remote { host, token } => {
                use mailapi::client::{Client, Error, Limits};
                let limits = Limits {
                    bytes: limit as u64,
                    ..Limits::default()
                };
                Client::connect(host, token)
                    .and_then(|client| client.download(id, part, limits, cancelled))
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

    /// Plusieurs pièces d'un message, sous [`MAX_INLINE_BYTES`] en tout. Dans l'ordre demandé.
    ///
    /// Une pièce qui manque n'empêche pas les autres. L'échec n'est rendu que s'il vaut pour
    /// toutes : message absent, démon trop ancien ou injoignable, renoncement.
    fn fetch_all(
        &self,
        id: i64,
        parts: &[usize],
        cancelled: &AtomicBool,
    ) -> Result<Vec<Option<Vec<u8>>>, Failure> {
        if let Self::Embedded(api) = self {
            return api.read_parts(id, parts, MAX_INLINE_BYTES).map_err(refused);
        }
        let next = AtomicUsize::new(0);
        let left = Mutex::new(MAX_INLINE_BYTES);
        let found = Mutex::new(vec![None; parts.len()]);
        let fatal = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..INLINE_LANES.min(parts.len()) {
                scope.spawn(|| {
                    loop {
                        let at = next.fetch_add(1, Ordering::Relaxed);
                        if at >= parts.len() || locked(&fatal).is_some() {
                            return;
                        }
                        let limit = *locked(&left);
                        match self.fetch(id, parts[at], limit, cancelled) {
                            Ok(bytes) => {
                                let mut left = locked(&left);
                                // Relu : d'autres ont pris leur part pendant le transfert.
                                if let Some(rest) = left.checked_sub(bytes.len()) {
                                    *left = rest;
                                    drop(left);
                                    locked(&found)[at] = Some(bytes);
                                }
                            }
                            Err((Reason::Missing | Reason::TooLarge | Reason::Refused, _)) => {}
                            Err(failure) => *locked(&fatal) = Some(failure),
                        }
                    }
                });
            }
        });
        let fatal = fatal.into_inner().unwrap_or_else(PoisonError::into_inner);
        let found = found.into_inner().unwrap_or_else(PoisonError::into_inner);
        match fatal {
            // Une coupure en route garde ce qui est arrivé ; un renoncement ne garde rien.
            Some((reason, _))
                if reason == Reason::Unreachable && found.iter().any(Option::is_some) =>
            {
                Ok(found)
            }
            Some(failure) => Err(failure),
            None => Ok(found),
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refused(source: maild::api::jsonrpc::PartError) -> Failure {
    use maild::api::jsonrpc::PartError;
    let reason = match source {
        PartError::Missing => Reason::Missing,
        PartError::TooLarge => Reason::TooLarge,
        PartError::Store => Reason::Refused,
    };
    (reason, source.to_string())
}

/// Une demande en file ou en cours.
struct Ticket {
    number: u64,
    order: Order,
    cancelled: Arc<AtomicBool>,
}

/// Une file et ses fils.
#[derive(Default)]
struct Queue {
    waiting: VecDeque<Ticket>,
    /// Ce qui est en train d'être servi. Chaque fil retire le sien par son numéro.
    running: Vec<Ticket>,
    lanes: usize,
    next: u64,
}

impl Queue {
    /// Les octets que gardent les enregistrements en attente.
    fn held(&self) -> usize {
        let known = |it: &Ticket| match &it.order {
            Order::Save { known, .. } => known.as_ref().map_or(0, |it| it.0.len()),
            _ => 0,
        };
        self.waiting.iter().map(known).sum()
    }
}

/// Les deux files. Une lecture n'attend jamais une écriture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Read,
    Save,
}

impl Way {
    const fn lanes(self) -> usize {
        match self {
            Self::Read => LANES,
            Self::Save => SAVE_LANES,
        }
    }
}

struct Shared {
    origin: Origin,
    downloads: Box<dyn Fn() -> Option<PathBuf> + Send + Sync>,
    drafts: Arc<pieces::Drafts>,
    outbox: Sender<Fetched>,
    wake: Box<dyn Fn() + Send + Sync>,
    reads: Mutex<Queue>,
    saves: Mutex<Queue>,
}

impl Shared {
    fn queue(&self, way: Way) -> MutexGuard<'_, Queue> {
        locked(match way {
            Way::Read => &self.reads,
            Way::Save => &self.saves,
        })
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
            let bytes = self
                .origin
                .fetch(id, part, mailapi::MAX_ATTACHMENT as usize, cancelled)?;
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
                let page = pieces::web_page(name, &bytes.0).map(Box::new);
                let drawing = pieces::is_drawing(name, &bytes.0);
                Ok(Outcome::Read(Box::new(Piece {
                    bytes,
                    class,
                    text,
                    drawing,
                    page,
                })))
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
            Order::Inline { id, wanted } => {
                let kept = &wanted[..wanted.len().min(MAX_INLINE)];
                let parts: Vec<usize> = kept.iter().map(|it| it.part).collect();
                let found = self.origin.fetch_all(*id, &parts, cancelled)?;
                if cancelled.load(Ordering::Relaxed) {
                    return Err(given_up());
                }
                let images: Vec<InlineImage> = kept
                    .iter()
                    .zip(found)
                    .filter_map(|(it, bytes)| {
                        let bytes = bytes.filter(|bytes| pieces::is_image(bytes))?;
                        Some(InlineImage {
                            cid: it.cid.clone(),
                            bytes: PartBytes(Arc::new(bytes)),
                        })
                    })
                    .collect();
                let missing = wanted.len() - images.len();
                Ok(Outcome::Inline { images, missing })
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
        pieces::save(&self.drafts, &dir, name, &bytes.0)
            .map(Outcome::Saved)
            .map_err(|source| {
                (
                    Reason::Refused,
                    format!("la pièce jointe n'a pas pu être enregistrée : {source}"),
                )
            })
    }

    /// Le corps d'un fil : la file jusqu'à ce qu'elle soit vide.
    fn run(&self, way: Way) {
        loop {
            let (number, order, cancelled) = {
                let mut queue = self.queue(way);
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
            self.queue(way).running.retain(|it| it.number != number);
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
    /// `drafts` tient les fichiers en cours d'écriture, que la fermeture efface.
    /// `downloads` dit où enregistrer ; il est appelé à chaque enregistrement, jamais au démarrage.
    pub fn new(
        origin: Origin,
        drafts: Arc<pieces::Drafts>,
        outbox: Sender<Fetched>,
        downloads: impl Fn() -> Option<PathBuf> + Send + Sync + 'static,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Shared {
            origin,
            downloads: Box::new(downloads),
            drafts,
            outbox,
            wake: Box::new(wake),
            reads: Mutex::default(),
            saves: Mutex::default(),
        }))
    }

    /// Met une demande en file. Rend la main aussitôt ; la réponse arrive par le canal.
    pub fn ask(&self, mut order: Order) {
        let way = order.way();
        let mut queue = self.0.queue(way);
        let key = order.key();
        let same = |it: &Ticket| it.order.key() == key && !it.cancelled.load(Ordering::Relaxed);
        if queue.waiting.iter().chain(&queue.running).any(same) {
            return;
        }
        if let Order::Save { known, .. } = &mut order {
            if queue.waiting.len() >= MAX_SAVES {
                drop(queue);
                let full = "trop d'enregistrements attendent déjà".to_owned();
                self.0.fail(key, (Reason::Refused, full));
                return;
            }
            let size = known.as_ref().map_or(0, |it| it.0.len());
            if queue.held().saturating_add(size) > HELD_BYTES {
                *known = None;
            }
        }
        queue.next += 1;
        let number = queue.next;
        queue.waiting.push_back(Ticket {
            number,
            order,
            cancelled: Arc::default(),
        });
        if queue.lanes >= way.lanes() {
            return;
        }
        queue.lanes += 1;
        drop(queue);

        let shared = Arc::clone(&self.0);
        let spawned = std::thread::Builder::new()
            .name("mailcore-shell-piece".to_owned())
            .spawn(move || shared.run(way));
        if let Err(source) = spawned {
            tracing::error!(%source, "fil des pièces non démarré");
            let mut queue = self.0.queue(way);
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
                        "l'ordinateur est trop chargé : réessayez".to_owned(),
                    ),
                );
            }
        }
    }

    /// Renonce à lire une pièce — ou, avec `None`, les images du corps d'un message. Chaque demande
    /// arrêtée répond [`Reason::Cancelled`]. **Un enregistrement n'est jamais arrêté** : il a été
    /// demandé pour plus tard, et son arrêt ne se dirait nulle part.
    pub fn cancel(&self, id: i64, part: Option<usize>) {
        let mut queue = self.0.queue(Way::Read);
        let ours = |it: &Ticket| it.order.key().stops_with(id, part);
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
        for way in [Way::Read, Way::Save] {
            let mut queue = self.0.queue(way);
            queue.waiting.clear();
            for ticket in &queue.running {
                ticket.cancelled.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Le dossier Téléchargements de l'utilisateur, là où le système le place.
pub fn downloads_dir() -> Option<PathBuf> {
    directories::UserDirs::new()?
        .download_dir()
        .map(std::path::Path::to_path_buf)
}
