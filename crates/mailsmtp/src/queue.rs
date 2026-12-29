//! La file d'envoi : **exactement une fois**, ou un doute assumé.
//!
//! ## Ce que ce module garantit, et ce qu'aucun module ne peut garantir
//!
//! SMTP ne permet pas de demander à un serveur « as-tu déjà reçu ce message ? ». Il n'existe
//! donc pas de code qui envoie exactement une fois face à une coupure arbitraire. Ce qui
//! existe, et ce que ce module tient :
//!
//! - **zéro perte.** Le message est dans le store avant qu'un octet ne sorte. Une coupure à
//!   n'importe quel instant laisse une ligne, visible, avec un état ;
//! - **zéro doublon.** Aucun message n'est remis automatiquement si le serveur a **peut-être**
//!   déjà le sien. La reprise est un choix de l'utilisateur, jamais un effet de bord d'un
//!   redémarrage ;
//! - **le doute est borné.** Il n'existe que sur la fenêtre entre le point final et la réponse
//!   du serveur. Partout ailleurs, l'état du store dit sans ambiguïté ce qui s'est passé.
//!
//! ## L'ordre d'écriture est le mécanisme, et il est ici seulement
//!
//! ```text
//!   store: 'sending'   (durable)
//!   réseau: EHLO, AUTH, MAIL FROM, RCPT TO, DATA  → 354
//!   store: 'committing' (durable)   ← la frontière
//!   réseau: le corps, puis le point final
//!   réseau: la réponse du serveur
//!   store: 'sent' ou 'failed'
//! ```
//!
//! Tué **avant** la frontière : le serveur a une transaction vide qu'il abandonne à son délai,
//! et la ligne est en `sending` — remise sans risque. Tué **après** : la ligne est en
//! `committing`, et personne ne la remet.
//!
//! Le sens de l'erreur est choisi. La frontière peut créer un **faux doute** — écrite, puis le
//! processus meurt avant le premier octet du corps. Un faux doute coûte une décision à
//! l'utilisateur ; l'inverse coûte un doublon chez le destinataire, et personne ne peut le
//! retirer.
//!
//! ## Pourquoi ce module est dans `mailsmtp` et non dans `maild`
//!
//! Parce que la règle qu'il applique est une lecture de [`Stage`], et que les deux doivent
//! rester d'accord. Séparés d'un crate, `Stage::Committing` pourrait gagner une variante — ou
//! `may_have_been_sent` changer de sens — sans que la file le voie. Ici, le compilateur les
//! tient ensemble.
//!
//! `maild` fournit le transport et la boucle ; il ne décide de rien.

use std::io::Read;
use std::time::{Duration, Instant};

use mailcore::store::blobs::BlobStore;
use mailcore::{Outgoing, SendState, Store};

use crate::client::Stage;
use crate::error::{Error, RETRY_COMING, Refusal, Result};

/// Le recul minimal entre deux tentatives, en secondes.
///
/// Une minute : un refus passager vient d'un quota ou d'une limitation de débit, et réessayer
/// dans la seconde ne fait qu'ajouter au débit qui a déclenché la limitation.
const BACKOFF: i64 = 60;

/// Le plafond du recul, en secondes.
///
/// Deux heures. Au-delà, la file cesserait d'être une file : un message écrit le matin partirait
/// le soir sans que rien ne l'explique à l'utilisateur.
const BACKOFF_CAP: i64 = 7_200;

/// Le plafond du recul après une **panne**, en secondes.
///
/// Un quart d'heure : rien ne dit quand le réseau revient, et un essai qui ne joint personne ne
/// coûte rien. Une coupure **pendant** le corps garde [`BACKOFF_CAP`], parce que chaque essai y
/// téléverse le message.
const OUTAGE_CAP: i64 = 900;

/// Combien de **refus** avant de rendre le message à l'utilisateur.
///
/// Une panne n'épuise pas ce crédit : voir [`Error::is_outage`].
///
/// Six, ce qui couvre une demi-heure de reculs successifs. Un serveur qui refuse six fois de
/// suite ne refuse plus passagèrement, quoi que dise son code.
const MAX_ATTEMPTS: u32 = 6;

/// La fenêtre de rétractation d'un envoi cliqué, en secondes.
///
/// Dix secondes. Le nombre vient de ce qu'il doit couvrir : le temps de lire la confirmation et
/// de réaliser qu'on s'est trompé de destinataire, ou qu'on a oublié la pièce jointe. Plus
/// court, l'annulation n'est pas atteignable ; plus long, l'envoi cesse d'être un envoi et
/// l'utilisateur se met à douter que son message soit parti.
///
/// Ce n'est **pas** un envoi différé : rien n'attend un événement, et fermer la fenêtre ne
/// change rien — `docs/PHASE-3.md` refusait « un envoi qui part quand l'application se ferme »,
/// et le facteur du démon rend cette objection sans objet.
pub const HOLD: i64 = 10;

/// Combien de temps réessayer d'écrire qu'un message est parti.
///
/// Un import tient la base une douzaine de secondes par lot et la reprend aussitôt : les cinq
/// secondes de `busy_timeout` n'y suffisent pas. Rien d'autre ne peut s'écrire pendant ce temps, donc
/// attendre ne retarde aucun autre envoi.
const SENT_PATIENCE: Duration = Duration::from_secs(300);

/// La même attente, une fois l'arrêt demandé : celle que l'arrêt laisse au job en cours, qui est le
/// plus souvent celui qui tient la base.
const SENT_PATIENCE_STOPPING: Duration = Duration::from_secs(20);

/// Le temps entre deux essais, pour une erreur rendue sans attendre.
const SENT_PAUSE: Duration = Duration::from_millis(250);

/// Ce que la file a besoin de savoir faire pour remettre un message.
///
/// ## Pourquoi un trait et pas la fonction de connexion
///
/// Trois raisons, dans l'ordre où elles comptent :
///
/// **Le test du critère 2 doit pouvoir mourir à un instant précis.** Un transport de test tue
/// le processus entre le `354` et le point final ; contre `tls::connect`, cet instant n'est pas
/// atteignable sans un vrai serveur.
///
/// **Les identifiants ne sont pas ici.** Ils viennent de `mailauth`, du trousseau du système, et
/// parfois d'un jeton à rafraîchir. Ce module n'a pas à connaître ce chemin.
///
/// **La frontière est un paramètre, pas une convention.** [`Transport::deliver`] reçoit le
/// rappel qui rend durable l'état `committing`, et son contrat est de l'appeler **entre** le
/// `354` et le point final. Une implémentation qui l'appellerait ailleurs casserait la garantie,
/// et le seul moyen de la lire est d'avoir le rappel dans la signature.
pub trait Transport {
    /// Remet un message, en appelant `frontier` entre l'acceptation du `DATA` et le point final.
    ///
    /// ## Le corps est un **flux**, et il ne se relit pas
    ///
    /// C'était une tranche, donc un message de 25 Mo vivait en mémoire du début à la fin de la
    /// remise. Le critère 3 de `docs/PHASE-3.md` borne la crête à 200 Mo et la règle 4 du
    /// `CLAUDE.md` interdit de charger un contenu entier : le corps passe donc du magasin de
    /// blobs au socket par un tampon de quelques kilooctets.
    ///
    /// **Conséquence pour l'implémenteur** : le flux se lit une fois. Un transport qui voudrait
    /// le relire — pour mesurer, pour réessayer — doit demander un nouveau flux à l'appelant,
    /// et il n'y a pas d'interface pour ça. C'est délibéré : réessayer **dans** une remise est
    /// exactement ce que la file existe pour empêcher.
    ///
    /// # Errors
    ///
    /// Ce que le serveur ou le réseau refuse. **L'étape portée par l'erreur décide de la
    /// suite** : voir [`Error::may_have_been_sent`].
    ///
    /// [`Error::may_have_been_sent`]: crate::Error::may_have_been_sent
    fn deliver(
        &mut self,
        job: &Outgoing,
        body: &mut dyn Read,
        frontier: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()>;
}

/// Ce qu'une tentative de remise a donné.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Le serveur a pris le message.
    Sent,
    /// Refus passager : la ligne repart en file, avec un recul.
    Deferred,
    /// Refus définitif, ou trop de tentatives : rendu à l'utilisateur.
    Failed,
    /// Le serveur a peut-être le message. **Rien d'automatique ne suivra.**
    Doubtful,
    /// La ligne n'était plus à remettre au moment de la prendre — annulée, remise par un autre
    /// remettant, reportée, ou tranchée — et **rien n'est parti**. Voir
    /// `mailcore::store::outbox::DeliveryLock`.
    NoLongerDue,
}

impl Outcome {
    /// Vrai si la ligne repassera par la boucle de remise.
    #[must_use]
    pub const fn will_be_retried(self) -> bool {
        matches!(self, Self::Deferred)
    }
}

/// Remet un message de la file, une fois.
///
/// ## L'ordre des écritures est la correction de cette fonction
///
/// C'est le seul endroit du projet où il est écrit, et c'est délibéré : le dupliquer, c'est
/// accepter qu'une copie dérive. Voir la documentation du module pour le déroulé.
///
/// ## Une erreur du store arrête l'envoi
///
/// Si la prise de la ligne échoue avant la remise, rien n'est envoyé. Si le rappel `frontier`
/// échoue, `deliver` doit renoncer **avant** le point final — c'est son contrat, et
/// [`Transport::deliver`] le dit. Sans la frontière sur le disque, envoyer serait indéfendable :
/// une coupure juste après laisserait une ligne en `sending`, donc remise, donc un doublon.
///
/// ## La ligne passée est une lecture **ancienne**, et elle est relue sous le verrou
///
/// `job` vient d'une lecture faite plus tôt — le lot de dix du facteur, la ligne que
/// `mail send` vient de mettre en file. Entre-temps, elle a pu être annulée, remise par un autre
/// remettant, reportée ou tranchée. Jusqu'au 2026-10-19, cette fonction écrivait `sending` sans
/// regarder : un message annulé partait quand même, et deux remettants sur un même store
/// envoyaient deux fois. Elle prend maintenant le verrou de remise du store, **relit** la ligne,
/// ne la prend que si elle est encore dans l'état relu, et rend [`Outcome::NoLongerDue`] sinon —
/// sans un octet sur le réseau. Voir `mailcore::store::outbox::DeliveryLock`.
///
/// ## L'état décide sur la relecture, pas sur la lecture de l'appelant
///
/// La lecture passée ne sert qu'à désigner la ligne. Un état douteux n'est jamais remis — c'est
/// la règle du critère 2, ici **en plus** du filtre SQL de `Store::deliverable`, parce qu'un
/// appelant peut passer une ligne qu'il a lue lui-même —, mais c'est la relecture qui le dit :
/// `mail send` relit sa ligne juste après l'avoir mise en file, et le facteur d'une coquille
/// ouverte peut l'avoir prise entre-temps. La refuser comme une faute de l'appelant faisait
/// échouer la commande sur un message parfaitement envoyé.
///
/// # Errors
///
/// [`Error::Unsendable`] si le corps est absent du magasin de blobs, ou si le verrou de remise
/// ou la relecture échouent. Les échecs de remise, eux, ne sont **pas** des erreurs de cette
/// fonction : ils sont écrits dans le store et rendus comme [`Outcome`] — et une ligne qui n'est
/// plus à remettre, douteuse comprise, rend [`Outcome::NoLongerDue`].
pub fn deliver_one(
    store: &Store,
    transport: &mut dyn Transport,
    job: &Outgoing,
    now: i64,
) -> Result<Outcome> {
    deliver_one_until(store, transport, job, now, &|| false)
}

/// [`deliver_one`], pour un appelant qui peut être arrêté.
///
/// `stopping` ne coupe jamais une remise. Il raccourcit une seule attente : celle d'une base occupée,
/// au moment d'écrire que le message est parti.
///
/// # Errors
///
/// Les mêmes que [`deliver_one`].
pub fn deliver_one_until(
    store: &Store,
    transport: &mut dyn Transport,
    job: &Outgoing,
    now: i64,
    stopping: &dyn Fn() -> bool,
) -> Result<Outcome> {
    // **Un seul remettant à la fois**, tenu jusqu'au retour de cette fonction : la ligne est
    // relue, prise, remise et consignée sous le même verrou.
    let lock = store
        .lock_delivery()
        .map_err(unavailable("le verrou de remise n'a pas pu être pris"))?;
    let fresh = store
        .outgoing(job.id)
        .map_err(unavailable("la file n'a pas pu être relue"))?;
    let Some(fresh) = fresh else {
        tracing::info!(job = job.id.0, "ligne disparue avant la remise : annulée");
        return Ok(Outcome::NoLongerDue);
    };
    let due = fresh.state.is_deliverable() && fresh.retry_after.is_none_or(|at| at <= now);
    if !due {
        tracing::info!(
            job = job.id.0,
            state = fresh.state.as_str(),
            "ligne plus à remettre : remise, reportée ou tranchée entre-temps"
        );
        return Ok(Outcome::NoLongerDue);
    }
    let job = &fresh;

    // Le corps est lu **avant** de marquer la ligne : un blob absent est un défaut local, et
    // marquer `sending` pour rien poserait une tentative que rien n'a tentée.
    let present = store
        .blobs()
        .contains(job.blob)
        .map_err(unavailable("magasin de blobs illisible"))?;
    if !present {
        return Err(Error::Unsendable {
            reason: "corps absent du magasin de blobs".to_owned(),
        });
    }
    // **Un flux, pas une tranche.** `read` chargerait les 25 Mo d'un message avec pièce
    // jointe ; `open` décompresse au fil de la lecture.
    let mut body = store
        .blobs()
        .open(job.blob)
        .map_err(unavailable("corps illisible dans le magasin de blobs"))?;

    // **Avant tout octet réseau.** Une coupure ici laisse la ligne en `sending`, donc
    // remettable — ce qui est exact, puisque rien n'est parti. Et la prise est conditionnelle :
    // une annulation arrivée entre la relecture et ici la fait échouer, et rien ne part.
    let claimed = store
        .claim_outgoing(job.id, job.state)
        .map_err(unavailable("la file n'a pas pu être marquée avant l'envoi"))?;
    if !claimed {
        tracing::info!(
            job = job.id.0,
            "ligne changée avant la prise : rien n'est parti"
        );
        return Ok(Outcome::NoLongerDue);
    }
    // **La ligne est à ce remettant, et il le dit.** Passé la frontière, elle est `committing`
    // pendant tout le transfert du corps : sans ce nom, l'interface la montrait douteuse à
    // chaque envoi. Le nom ne vaut que tant que le verrou est tenu, donc une mort en plein
    // transfert laisse bien un doute — voir `Store::in_flight`.
    lock.announce(job.id);

    // `Some` si la frontière n'a pas été franchie : avec la panne du store, ou `None` si c'est la
    // ligne qui avait changé.
    let mut uncrossed: Option<Option<String>> = None;
    let outcome = {
        let mut frontier = || -> Result<()> {
            let unwritten = match store.cross_frontier(job.id) {
                Ok(true) => return Ok(()),
                Ok(false) => None,
                Err(source) => {
                    tracing::warn!(job = job.id.0, %source, "frontière du doute non écrite");
                    let said = if source.is_locked() {
                        "la base était occupée"
                    } else {
                        source.for_client()
                    };
                    Some(said.to_owned())
                }
            };
            let reason = match &unwritten {
                None => "la ligne n'était plus en cours d'envoi au moment du corps".to_owned(),
                Some(source) => {
                    format!("la frontière du doute n'a pas pu être écrite : {source}")
                }
            };
            uncrossed = Some(unwritten);
            Err(Error::Unsendable { reason })
        };
        transport.deliver(job, &mut body, &mut frontier)
    };

    match outcome {
        Ok(()) => {
            // **Inconditionnelle, et c'est voulu.** Pendant le transfert du corps, la ligne est
            // `committing`. Depuis le 2026-10-19 elle est montrée « en cours » et `resolve_doubt` la
            // refuse — mais seulement si le nom et le verrou se lisent : une lecture ratée penche
            // vers le doute, et l'utilisateur peut alors trancher. S'il a cliqué « Renvoyer », une
            // écriture conditionnée à `committing` ne s'appliquerait pas : la ligne resterait en
            // file, et le message — qui vient de partir — repartirait.
            record_sent(store, job, now, stopping)?;
            tracing::info!(job = job.id.0, "message remis");
            Ok(Outcome::Sent)
        }
        // Le doute passe avant tout le reste, même contre un transport qui aurait ignoré le refus
        // de la frontière.
        Err(failure) if failure.may_have_been_sent() => settle(store, job, now, &failure),
        Err(failure) => match uncrossed {
            None => settle(store, job, now, &failure),
            Some(Some(unwritten)) => postpone(store, job, now, &unwritten),
            // Quelqu'un d'autre a décidé de cette ligne : son écriture reste la dernière.
            Some(None) => {
                tracing::warn!(
                    job = job.id.0,
                    "ligne changée avant le corps : rien n'est parti, rien n'est réécrit"
                );
                Ok(Outcome::NoLongerDue)
            }
        },
    }
}

/// Une panne de **notre** store, sans son chemin : la phrase va dans la file et chez le client, qui
/// peut être une autre machine. La cause est au journal.
fn unavailable(what: &'static str) -> impl FnOnce(mailcore::Error) -> Error {
    move |source| {
        tracing::warn!(%source, "{what}");
        Error::Unsendable {
            reason: what.to_owned(),
        }
    }
}

/// Remet en attente un message que **notre** store a empêché de partir.
///
/// La frontière n'a pas pu s'écrire — un import tient le verrou plus de cinq secondes, le disque est
/// plein —, donc le transport a renoncé avant le corps. Personne n'a refusé : le premier incident de
/// ce genre donnait pourtant `failed`, sans bouton. Comme une panne de réseau, il ne compte pas vers
/// l'abandon.
///
/// Une écriture qui rend une erreur a pu aboutir quand même. Si la ligne se relit `committing`, elle
/// y reste : c'est un faux doute, et la règle est qu'aucun `committing` ne repart seul.
fn postpone(store: &Store, job: &Outgoing, now: i64, unwritten: &str) -> Result<Outcome> {
    let crossed = store
        .outgoing(job.id)
        .is_ok_and(|it| it.is_some_and(|it| it.state == SendState::Committing));
    if crossed {
        tracing::warn!(job = job.id.0, "frontière écrite malgré l'erreur : doute");
        return Ok(Outcome::Doubtful);
    }
    let attempts = job.attempts.saturating_add(1);
    let lasting = if attempts >= MAX_ATTEMPTS {
        " Si ça dure, vérifiez la place sur le disque, ou annulez le message."
    } else {
        ""
    };
    let text = format!(
        "La file d'envoi était occupée ou illisible : le message n'est pas parti. \
         {RETRY_COMING}{lasting} ({unwritten})"
    );
    defer(
        store,
        job,
        now,
        &text,
        attempts,
        backoff(attempts).min(OUTAGE_CAP),
    )
}

/// Remet la ligne en file, avec sa phrase et son échéance.
fn defer(
    store: &Store,
    job: &Outgoing,
    now: i64,
    text: &str,
    attempts: u32,
    delay: i64,
) -> Result<Outcome> {
    store
        .record_attempt(
            job.id,
            SendState::Queued,
            now,
            Some(text),
            Some(now.saturating_add(delay)),
            false,
        )
        .map_err(unavailable("report non consigné"))?;
    tracing::info!(job = job.id.0, attempts, delay, "envoi reporté");
    Ok(Outcome::Deferred)
}

/// Écrit qu'un message est parti, en réessayant tant que la base est occupée.
///
/// **La seule écriture dont l'échec fait croire à un doute** : le serveur a le message, et la ligne
/// resterait `committing` sans remettant. L'utilisateur pourrait la « renvoyer », et le destinataire
/// recevrait deux fois. L'appelant tient le verrou de remise pendant toute l'attente : la ligne est
/// donc montrée « en cours », et personne ne peut la trancher. Le serveur n'est jamais rappelé.
fn record_sent(store: &Store, job: &Outgoing, now: i64, stopping: &dyn Fn() -> bool) -> Result<()> {
    let started = Instant::now();
    let mut stopped: Option<Instant> = None;
    let mut said = false;
    loop {
        let source = match store.record_attempt(job.id, SendState::Sent, now, None, None, false) {
            Ok(()) => return Ok(()),
            Err(source) => source,
        };
        if stopped.is_none() && stopping() {
            stopped = Some(Instant::now());
        }
        let over = started.elapsed() >= SENT_PATIENCE
            || stopped.is_some_and(|it| it.elapsed() >= SENT_PATIENCE_STOPPING);
        if over {
            return Err(unavailable("envoi réussi, écriture de l'état impossible")(
                source,
            ));
        }
        // Une fois, pas à chaque essai : il peut y en avoir plus de mille.
        if !std::mem::replace(&mut said, true) {
            tracing::warn!(job = job.id.0, %source, "message parti, base occupée : l'écriture est réessayée");
        }
        std::thread::sleep(SENT_PAUSE);
    }
}

/// La réponse complète que le serveur a donnée après le point final, s'il en a donné une.
///
/// Elle remplace la phrase de la famille du refus : celle-là dit « renvoyez le message », et sur un
/// doute c'est le conseil qui fait un doublon. L'état ne change pas pour autant — critère 2.
fn said_after_the_message(failure: &Error) -> Option<String> {
    match failure {
        Error::Transient {
            stage: Stage::Committing,
            code,
            reason,
        }
        | Error::Rejected {
            stage: Stage::Committing,
            code,
            reason,
        } => Some(format!(
            "{}{code} {}",
            mailcore::SERVER_SAID,
            displayable(reason)
        )),
        _ => None,
    }
}

/// Le texte d'un serveur, tel qu'on peut le montrer : une seule ligne, bornée, sans rien qui efface
/// l'écran ou change le sens de lecture.
fn displayable(text: &str) -> String {
    /// Assez pour une phrase et une adresse de page d'aide.
    const SHOWN: usize = 300;

    let hidden = |it: char| {
        matches!(it, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
    };
    let visible: String = text
        .chars()
        .filter(|it| !hidden(*it))
        .map(|it| if it.is_control() { ' ' } else { it })
        .collect();
    let words = visible.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut shown: String = words.chars().take(SHOWN).collect();
    if shown.len() < words.len() {
        shown.push('…');
    }
    shown
}

/// Écrit ce qu'un échec veut dire, et rend le verdict.
///
/// ## Le doute est lu sur l'étape, pas sur le code
///
/// [`Error::may_have_been_sent`] est vrai pour [`Stage::Committing`] et pour rien d'autre. Un
/// `451` avant le `DATA` et un `451` après le point final portent le même code et n'ont pas le
/// même sens : le premier se réessaie, le second ne se réessaie jamais.
fn settle(store: &Store, job: &Outgoing, now: i64, failure: &Error) -> Result<Outcome> {
    // **La phrase se compose après la décision, pas avant.** « L'envoi est réessayé
    // automatiquement » n'est vrai que si la file va vraiment réessayer, et elle ne le sait
    // qu'ici. Composer d'abord était le défaut trouvé par
    // `a_transient_refusal_that_gave_up_stops_promising_an_automatic_retry` : la promesse
    // survivait à l'épuisement des tentatives, sur une ligne `failed` que rien ne bougerait
    // plus.
    let attempts = job.attempts.saturating_add(1);
    // **Une panne n'abandonne jamais.** Compter les essais sans réseau comme des refus rendait
    // `failed` un message que personne n'avait refusé, après une demi-heure hors ligne. Le doute
    // passe avant tout : une panne après le point final ne se réessaie pas.
    let retrying = !failure.may_have_been_sent()
        && failure.retryable()
        && (failure.is_outage() || attempts < MAX_ATTEMPTS);
    let text = said_after_the_message(failure)
        .unwrap_or_else(|| message_for_user(failure, retrying, attempts));
    // Le bit que l'interface consulte avant d'offrir « Renvoyer ». Il n'a de sens que sur une
    // ligne finie : tant que la file réessaie, il n'y a rien à renvoyer à la main.
    let resendable = !retrying && failure.worth_resending();

    if failure.may_have_been_sent() {
        // **La ligne du critère 2.** L'état reste `committing` : il y a été écrit avant le point
        // final, et `record_attempt` ne fait qu'ajouter le texte que l'utilisateur lira. Aucune
        // date de reprise n'est posée, parce qu'aucune reprise n'aura lieu sans lui.
        store
            // `false` : un envoi douteux ne se renvoie pas d'un clic. Sa sortie est
            // `Store::resolve_doubt`, qui demande d'avoir vérifié chez le fournisseur — c'est le
            // critère 2, et c'est la seule décision du projet qu'on ne raccourcit pas.
            .record_attempt(job.id, SendState::Committing, now, Some(&text), None, false)
            .map_err(unavailable("doute non consigné"))?;
        tracing::warn!(
            job = job.id.0,
            stage = %Stage::Committing,
            "envoi douteux : le serveur a peut-être le message, aucune reprise automatique"
        );
        return Ok(Outcome::Doubtful);
    }

    if retrying {
        let delay = match failure {
            _ if !failure.is_outage() => backoff(attempts),
            Error::Network {
                stage: Stage::Data, ..
            } => backoff(attempts),
            _ => backoff(attempts).min(OUTAGE_CAP),
        };
        return defer(store, job, now, &text, attempts, delay);
    }

    store
        .record_attempt(
            job.id,
            SendState::Failed,
            now,
            Some(&text),
            None,
            resendable,
        )
        .map_err(unavailable("échec non consigné"))?;
    tracing::warn!(job = job.id.0, attempts, "envoi abandonné");
    Ok(Outcome::Failed)
}

/// Le recul avant la tentative suivante.
///
/// Doublement à chaque fois, plafonné. `saturating_mul` plutôt qu'un décalage : une tentative
/// numéro trente déborderait, et un débordement rendrait un recul négatif — donc une reprise
/// immédiate, en boucle.
fn backoff(attempts: u32) -> i64 {
    let factor = 1_i64 << attempts.saturating_sub(1).min(20);
    BACKOFF.saturating_mul(factor).min(BACKOFF_CAP)
}

/// Le texte que l'utilisateur lira — critère 8.
///
/// ## Ce qu'il ne contient pas
///
/// Pas de secret : les seules erreurs qui en approchent sont les refus d'authentification, et
/// [`Error::AuthRefused`] ne porte que ce que le serveur a répondu. Pas de code nu non plus :
/// l'affichage de `Error` dit toujours ce qui s'est passé en français avant de donner le code.
///
/// `retrying` dit si la file va réessayer d'elle-même. C'est ce qui décide de la fin de la
/// phrase — voir [`Refusal::advice`].
fn message_for_user(failure: &Error, retrying: bool, attempts: u32) -> String {
    if failure.is_outage() {
        let what = match failure {
            Error::Tls { .. } => "La connexion chiffrée au serveur d'envoi a échoué",
            Error::Network {
                stage: Stage::Greeting,
                ..
            } => "Le serveur d'envoi n'a pas pu être joint",
            _ => "La connexion au serveur d'envoi s'est coupée",
        };
        // Au-delà, ce n'est plus un trajet en train : la configuration peut être en cause, et un
        // message qui réessaie sans fin doit dire comment en sortir.
        let lasting = if attempts >= MAX_ATTEMPTS || matches!(failure, Error::Tls { .. }) {
            " Si ça dure, vérifiez le serveur d'envoi du compte, ou annulez le message."
        } else {
            ""
        };
        return format!("{what} : le message n'est pas parti. {RETRY_COMING}{lasting} ({failure})");
    }
    // **La phrase d'abord, le détail ensuite.** L'affichage de `Error` nomme l'étape et le code
    // — utile pour enquêter, insuffisant pour agir. Le critère 8 demande que l'utilisateur voie
    // *quoi faire* ; la famille du refus le dit, et le texte du serveur reste derrière pour qui
    // veut regarder.
    match failure.refusal() {
        // Un refus passager qui a épuisé son crédit : rien n'est à corriger, quelle que soit la
        // famille. « Vérifiez l'adresse » sur un `450` enverrait chercher une faute de frappe.
        Some(family) if !retrying && matches!(failure, Error::Transient { .. }) => {
            format!("{} {} ({failure})", family.cause(), Refusal::Quota.action())
        }
        Some(family) => format!("{} ({failure})", family.advice(retrying)),
        None => match failure {
            Error::Malformed { .. } if !failure.may_have_been_sent() => format!(
                "Le serveur d'envoi a répondu de façon illisible : le message n'est pas parti. \
                 Renvoyez-le plus tard. ({failure})"
            ),
            Error::MissingCapability { .. } | Error::InvalidHost { .. } => format!(
                "Le serveur d'envoi du compte ne convient pas : le message n'est pas parti. \
                 Vérifiez ce serveur, puis renvoyez le message. ({failure})"
            ),
            _ => failure.to_string(),
        },
    }
}

/// Assemble un brouillon et le met en file, **sans le tenir en mémoire**.
///
/// ## Un seul endroit assemble et met en file
///
/// `mail send` et `outbox.send` en avaient chacun leur copie, et elles ont divergé le jour où
/// l'assemblage est devenu streamé : la CLI aurait gardé le chemin en mémoire. Une copie de
/// plus, c'est une copie qui ne recevra pas la correction suivante.
///
/// ## L'ordre : le blob, puis la ligne
///
/// Une ligne de file qui pointe vers un blob absent serait un message perdu que rien ne
/// signale. Un blob que plus aucune ligne ne désigne est de la place — `mail doctor` le compte,
/// et c'est le sens de l'erreur qu'on veut.
///
/// ## Les pièces jointes restent dans le magasin après coup
///
/// Le message assemblé contient leur base64, qui n'est pas le même contenu que le fichier
/// brut : les deux blobs coexistent, et celui de la pièce devient orphelin dès la mise en file.
/// `Store::orphan_blobs` le compte et `mail doctor` le dit. Le supprimer ici demanderait de
/// savoir qu'aucun brouillon rangé ne l'utilise (`draft_attachments`) ; la purge, elle, le sait.
///
/// ## `hold` est la fenêtre pendant laquelle l'utilisateur peut encore se rétracter
///
/// Un clic est le consentement, et il le reste : le message part, sans qu'on redemande. Mais
/// entre le clic et le départ, un délai coûte zéro à qui ne s'en sert pas et sauve celui qui
/// s'est trompé de destinataire. Ce n'est pas un envoi différé — rien n'attend un événement,
/// et fermer la fenêtre ne change rien, puisque c'est le facteur du démon qui remet.
///
/// Le délai s'écrit en `retry_after` et passe donc par la porte qui existe déjà : il ne touche
/// pas `state`, donc il ne touche pas la règle du critère 2. Voir [`Store::enqueue`].
///
/// **`0` veut dire tout de suite**, et c'est ce que passe un appelant qui remet lui-même juste
/// après : `mail send` ouvre la connexion dans la foulée, sans passer par
/// [`Store::deliverable`], donc un maintien n'y retarderait rien — il ne ferait que mentir sur
/// ce qui va se produire.
///
/// # Errors
///
/// [`Error::Unsendable`] si le brouillon n'est pas envoyable ou si une pièce jointe est absente
/// du magasin, [`Error::Network`] — étape `Data` — sur une erreur d'écriture.
pub fn stage(
    store: &Store,
    account: mailcore::AccountId,
    draft: &crate::compose::Draft,
    now: i64,
    hold: i64,
) -> Result<(mailcore::OutboxId, u64)> {
    let content = write_content(store.blobs(), draft, now)?;
    record(store, account, draft, content, now, hold)
}

/// Un message assemblé et durable dans le magasin, que **rien ne désigne encore**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "sans `record`, le message n'est pas en file"]
pub struct Content {
    blob: mailcore::BlobHash,
    size: u64,
}

/// La première moitié de [`stage`] : le message, en flux, dans le magasin.
///
/// **Le magasin seul, pas le store** : rien ici ne demande la base, donc `outbox.send` l'appelle sans
/// tenir la boîte. Relevé le 2026-12-22 : un disque saturé retient ce `fsync` deux minutes, et toute
/// lecture attendait avec lui.
///
/// # Errors
///
/// Comme [`stage`].
pub fn write_content(
    blobs: &dyn BlobStore,
    draft: &crate::compose::Draft,
    now: i64,
) -> Result<Content> {
    let mut sink = blobs
        .put_writer()
        .map_err(unavailable("le magasin de blobs n'accepte pas d'écriture"))?;
    // Le compteur enveloppe le puits : la taille du message n'est connue qu'en l'écrivant, et
    // `SIZE` en a besoin. La compter en relisant le blob demanderait de le décompresser en
    // entier — voir la migration v7 du store.
    let mut counting = Counting {
        sink: &mut sink,
        written: 0,
    };
    draft.write_to(&mut counting, now, &mut |hash| {
        blobs
            .open(hash)
            .map_err(unavailable("pièce jointe introuvable"))
            .map(|it| Box::new(it) as Box<dyn std::io::Read>)
    })?;
    let size = counting.written;

    let blob = sink
        .finish()
        .map_err(unavailable("le message n'a pas pu être rangé"))?
        .hash;
    Ok(Content { blob, size })
}

/// La seconde moitié de [`stage`] : la ligne de file, et elle seule. `now` est l'instant de la mise en
/// file, dont `hold` part — pas celui où l'écriture du contenu a commencé.
///
/// # Errors
///
/// [`Error::Unsendable`] si la ligne ne s'écrit pas : le contenu est alors un orphelin que
/// `mail doctor` compte, et rien n'est en file.
pub fn record(
    store: &Store,
    account: mailcore::AccountId,
    draft: &crate::compose::Draft,
    content: Content,
    now: i64,
    hold: i64,
) -> Result<(mailcore::OutboxId, u64)> {
    let recipients: Vec<String> = draft
        .envelope_recipients()
        .iter()
        .map(|it| it.addr().to_owned())
        .collect();
    let not_before = (hold > 0).then(|| now.saturating_add(hold));
    let id = store
        .enqueue(
            account,
            content.blob,
            draft.from.addr(),
            &recipients,
            content.size,
            now,
            not_before,
        )
        .map_err(unavailable("mise en file impossible"))?;
    tracing::info!(job = id.0, size = content.size, hold, "message mis en file");
    Ok((id, content.size))
}

/// Un puits qui compte ce qu'il laisse passer.
struct Counting<'a> {
    sink: &'a mut Box<dyn mailcore::store::blobs::BlobSink>,
    written: u64,
}

impl std::io::Write for Counting<'_> {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.sink.write_all(buffer)?;
        self.written = self.written.saturating_add(buffer.len() as u64);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use mailcore::{AccountId, AccountKind, BlobHash, OutboxId};

    /// Un store neuf, avec un compte et un corps de message dans les blobs.
    fn fixture() -> (tempfile::TempDir, Store, AccountId, BlobHash) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let store = Store::open(&root).unwrap();
        let account = {
            let writer = store.writer().unwrap();
            let id = writer
                .upsert_account(AccountKind::Imap.as_str(), "compte")
                .unwrap();
            writer.commit().unwrap();
            id
        };
        let blob = store
            .blobs()
            .put(b"From: marie@exemple.fr\r\n\r\nbonjour\r\n")
            .unwrap()
            .hash;
        (dir, store, account, blob)
    }

    /// Une coupure entre les deux moitiés de `stage` : au redémarrage, rien n'est en file, et le
    /// contenu est un orphelin que le ménage reprend.
    #[test]
    fn a_content_without_its_line_is_an_orphan_and_never_a_message() {
        use crate::compose::{Address, Draft};
        let (dir, store, account, _blob) = fixture();
        let address = |it| Address::parse(it, None).unwrap();
        let draft = Draft::new(
            address("marie@exemple.fr"),
            vec![address("jean@ailleurs.fr")],
            "un sujet",
            "un corps",
        );
        let before = store.orphan_blobs().unwrap();
        let content = write_content(store.blobs(), &draft, 1_000).unwrap();
        drop(store);

        let root = camino::Utf8Path::from_path(dir.path()).unwrap();
        let store = Store::open(root).unwrap();
        assert!(store.outbox().unwrap().is_empty());
        assert_eq!(store.orphan_blobs().unwrap(), before + 1);

        // Et la ligne écrite, il ne l'est plus : le même contenu, sans avoir été réécrit.
        let (id, size) = record(&store, account, &draft, content, 1_000, 10).unwrap();
        assert_eq!(store.orphan_blobs().unwrap(), before);
        let line = store.outgoing(id).unwrap().unwrap();
        assert_eq!((line.size, line.retry_after), (size, Some(1_010)));
    }

    fn enqueue(store: &Store, account: AccountId, blob: BlobHash) -> Outgoing {
        let id = store
            .enqueue(
                account,
                blob,
                "marie@exemple.fr",
                &["jean@ailleurs.fr".to_owned()],
                // La taille : les tests de la file ne la lisent pas, mais `SIZE` en dépend.
                42,
                1_000,
                None,
            )
            .unwrap();
        store.outgoing(id).unwrap().unwrap()
    }

    /// Un transport scripté : il décide où il échoue, et il note ce qu'il a fait.
    struct Scripted {
        /// Ce que la remise rend. `None` pour un succès.
        failure: Option<Error>,
        /// Faux si le transport doit échouer **avant** d'appeler la frontière.
        cross_frontier: bool,
        /// Vrai après un appel à la frontière.
        crossed: bool,
        /// Les octets qu'on lui a donnés.
        body: Vec<u8>,
    }

    impl Scripted {
        fn succeeding() -> Self {
            Self {
                failure: None,
                cross_frontier: true,
                crossed: false,
                body: Vec::new(),
            }
        }

        fn failing(failure: Error, cross_frontier: bool) -> Self {
            Self {
                failure: Some(failure),
                cross_frontier,
                crossed: false,
                body: Vec::new(),
            }
        }
    }

    impl Transport for Scripted {
        fn deliver(
            &mut self,
            _job: &Outgoing,
            body: &mut dyn Read,
            frontier: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            // Le flux est lu **en entier** pour que les tests puissent l'inspecter. Un vrai
            // transport ne le fait pas : c'est le point du critère 3.
            self.body.clear();
            body.read_to_end(&mut self.body)
                .map_err(|source| Error::Network {
                    stage: crate::Stage::Data,
                    source,
                })?;
            if self.cross_frontier {
                frontier()?;
                self.crossed = true;
            }
            match self.failure.take() {
                Some(failure) => Err(failure),
                None => Ok(()),
            }
        }
    }

    fn refusal(stage: Stage, code: u16) -> Error {
        Error::from_reply(
            stage,
            &crate::Reply {
                code,
                lines: vec!["ce que le serveur a dit".to_owned()],
            },
        )
    }

    #[test]
    fn a_successful_send_ends_in_sent_and_hands_over_the_body() {
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Scripted::succeeding();

        let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();
        assert_eq!(outcome, Outcome::Sent);
        assert!(transport.crossed, "la frontière n'a pas été franchie");
        assert!(
            transport.body.starts_with(b"From: marie@exemple.fr"),
            "le corps donné au transport n'est pas celui du blob"
        );

        let after = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(after.state, SendState::Sent);
        assert_eq!(after.attempts, 1);
        assert_eq!(after.tried_at, Some(2_000));
        assert!(after.retry_after.is_none());
    }

    /// Un transport qui regarde la file pendant le transfert du corps, comme le ferait un écran.
    struct Watching<'a> {
        store: &'a Store,
        /// Ce que la file disait, la frontière passée : la ligne en cours, et les douteuses.
        seen: Option<(Option<OutboxId>, Vec<OutboxId>)>,
    }

    impl Transport for Watching<'_> {
        fn deliver(
            &mut self,
            _job: &Outgoing,
            _body: &mut dyn Read,
            frontier: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            frontier()?;
            let doubtful = self.store.doubtful().unwrap();
            self.seen = Some((
                self.store.in_flight().unwrap(),
                doubtful.into_iter().map(|line| line.id).collect(),
            ));
            Ok(())
        }
    }

    #[test]
    fn a_line_whose_body_is_on_the_wire_is_shown_in_flight_not_doubtful() {
        // **Le défaut du 2026-10-19** : la frontière franchie, la ligne est `committing` tout le
        // temps du corps, et l'interface affichait « état incertain » à chaque envoi.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Watching {
            store: &store,
            seen: None,
        };

        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::Sent
        );
        let (moving, doubtful) = transport.seen.unwrap();
        assert_eq!(
            moving,
            Some(job.id),
            "la remise n'a pas dit quelle ligne elle tenait"
        );
        assert!(
            doubtful.is_empty(),
            "la ligne en cours a été comptée douteuse"
        );
        // Et la remise finie, plus rien n'est en cours.
        assert_eq!(store.in_flight().unwrap(), None);
    }

    #[test]
    fn a_failure_after_the_final_dot_leaves_the_line_doubtful_and_out_of_the_queue() {
        // **Le critère 2, sur le store.** L'erreur porte `Committing` : le serveur a peut-être
        // le message. La ligne reste douteuse et ne repasse par aucune boucle.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Scripted::failing(refusal(Stage::Committing, 451), true);

        let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();
        assert_eq!(outcome, Outcome::Doubtful);
        assert!(!outcome.will_be_retried());

        let after = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(after.state, SendState::Committing);
        assert!(after.state.is_doubtful());
        assert!(
            after.retry_after.is_none(),
            "une date de reprise a été posée sur un envoi douteux"
        );
        assert!(
            store.deliverable(9_999_999, 10).unwrap().is_empty(),
            "un envoi douteux est remis automatiquement"
        );
        assert_eq!(store.doubtful().unwrap().len(), 1);
    }

    #[test]
    fn a_reply_after_the_final_dot_is_shown_and_decides_nothing() {
        for code in [451, 554] {
            let (_dir, store, account, blob) = fixture();
            let job = enqueue(&store, account, blob);
            let hostile = format!(
                "5.7.1 refus\u{e9}\u{1b}[2J\r\nX\u{202e}y\u{200b}z {}",
                "w".repeat(5_000)
            );
            let failure = if code < 500 {
                Error::Transient {
                    stage: Stage::Committing,
                    code,
                    reason: hostile,
                }
            } else {
                Error::Rejected {
                    stage: Stage::Committing,
                    code,
                    reason: hostile,
                }
            };
            let outcome =
                deliver_one(&store, &mut Scripted::failing(failure, true), &job, 2_000).unwrap();

            // Rien n'a bougé : en doute, hors de la file, sans « Renvoyer ».
            assert_eq!(outcome, Outcome::Doubtful);
            let line = store.outgoing(job.id).unwrap().unwrap();
            assert_eq!(line.state, SendState::Committing);
            assert!(!line.resendable);
            assert!(line.retry_after.is_none());
            assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());

            let said = line.server_reply().unwrap();
            assert!(
                said.starts_with(&format!("{code} 5.7.1 refusé [2J Xyz www")),
                "{said}"
            );
            assert!(said.chars().count() <= 310 && said.ends_with('…'), "{said}");
            assert!(!line.last_error.unwrap().contains("envoyez"));
        }

        // Le contrôle : une coupure n'a pas de réponse à montrer.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut cut = Scripted::failing(outage(Stage::Committing), true);
        deliver_one(&store, &mut cut, &job, 2_000).unwrap();
        let line = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(
            (line.state, line.server_reply()),
            (SendState::Committing, None)
        );
    }

    #[test]
    fn a_transient_failure_before_the_body_goes_back_to_the_queue_with_a_delay() {
        // Le contrôle négatif du test ci-dessus : un `451` **avant** le corps porte le même code
        // et n'a pas le même sens. Sans ce test, une implémentation qui rendrait tout douteux
        // passerait le précédent et ne remettrait plus jamais rien.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Scripted::failing(refusal(Stage::Recipient, 451), false);

        let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();
        assert_eq!(outcome, Outcome::Deferred);
        assert!(outcome.will_be_retried());

        let after = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(after.state, SendState::Queued);
        assert_eq!(after.retry_after, Some(2_000 + BACKOFF));
        assert!(
            store.deliverable(2_000, 10).unwrap().is_empty(),
            "le recul n'est pas respecté"
        );
        assert_eq!(store.deliverable(2_000 + BACKOFF, 10).unwrap().len(), 1);
    }

    #[test]
    fn a_permanent_refusal_comes_back_to_the_user_without_a_retry() {
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Scripted::failing(refusal(Stage::Recipient, 550), false);

        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::Failed
        );
        let after = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(after.state, SendState::Failed);
        assert!(after.last_error.is_some(), "l'utilisateur n'a rien à lire");
        assert!(store.deliverable(9_999_999, 10).unwrap().is_empty());
    }

    #[test]
    fn a_doubtful_line_is_refused_even_when_handed_over_directly() {
        // La deuxième barrière : le filtre SQL de `Store::deliverable` ne protège que les
        // appelants qui l'utilisent. Un appelant qui lit la ligne lui-même se heurte à celle-ci.
        //
        // **Ce que ce test vérifie a changé de forme le 2026-10-19, pas de fond.** Il attendait
        // une erreur ; il attend maintenant `NoLongerDue`. Sa raison écrite — un message douteux
        // ne part pas, même passé à la main — tient toujours, et c'est elle qu'il vérifie : rien
        // n'arrive au transport. L'erreur, elle, faisait échouer `mail send` sur un message que
        // le facteur d'une coquille ouverte venait d'envoyer — voir `deliver_one`.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        store
            .commit_outgoing(job.id, SendState::Committing)
            .unwrap();
        let doubtful = store.outgoing(job.id).unwrap().unwrap();

        let mut transport = Scripted::succeeding();
        let outcome = deliver_one(&store, &mut transport, &doubtful, 2_000).unwrap();
        assert_eq!(outcome, Outcome::NoLongerDue);
        assert!(
            transport.body.is_empty(),
            "le corps est parti au transport malgré le refus"
        );
        assert_eq!(
            store.outgoing(job.id).unwrap().unwrap().state,
            SendState::Committing,
            "le doute a été effacé"
        );
    }

    #[test]
    fn a_line_marked_sending_is_taken_again() {
        // Le rattrapage d'un processus tué avant le corps. Ne pas le reprendre serait une perte.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        store.commit_outgoing(job.id, SendState::Sending).unwrap();
        let resumed = store.outgoing(job.id).unwrap().unwrap();

        let mut transport = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut transport, &resumed, 2_000).unwrap(),
            Outcome::Sent
        );
    }

    #[test]
    fn a_missing_body_is_refused_before_anything_leaves() {
        let (_dir, store, account, _blob) = fixture();
        let job = enqueue(&store, account, BlobHash::from_bytes([9_u8; 32]));
        let mut transport = Scripted::succeeding();

        let outcome = deliver_one(&store, &mut transport, &job, 2_000);
        assert!(matches!(outcome, Err(Error::Unsendable { .. })));
        assert!(transport.body.is_empty());
        // La ligne n'a pas été marquée `sending` : rien n'a été tenté.
        assert_eq!(
            store.outgoing(job.id).unwrap().unwrap().state,
            SendState::Queued
        );
    }

    #[test]
    fn the_backoff_doubles_and_never_goes_backwards() {
        assert_eq!(backoff(1), BACKOFF);
        assert_eq!(backoff(2), BACKOFF * 2);
        assert_eq!(backoff(3), BACKOFF * 4);
        assert_eq!(backoff(MAX_ATTEMPTS), BACKOFF * 32);
        // Le plafond, et surtout : jamais négatif. Un recul négatif serait une reprise
        // immédiate en boucle, ce qui est comment on se fait bloquer par un fournisseur.
        for attempts in [0_u32, 1, 20, 40, 100, u32::MAX] {
            let delay = backoff(attempts);
            assert!(delay > 0, "recul nul ou négatif à {attempts} tentatives");
            assert!(delay <= BACKOFF_CAP, "recul au-dessus du plafond");
        }
    }

    #[test]
    fn too_many_attempts_stops_retrying_a_retryable_failure() {
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        // La ligne a déjà épuisé son crédit.
        for _ in 0..MAX_ATTEMPTS {
            store
                .record_attempt(
                    job.id,
                    SendState::Queued,
                    1_500,
                    Some("occupé"),
                    None,
                    false,
                )
                .unwrap();
        }
        let worn = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(worn.attempts, MAX_ATTEMPTS);

        let mut transport = Scripted::failing(refusal(Stage::Sender, 451), false);
        let outcome = deliver_one(&store, &mut transport, &worn, 2_000).unwrap();
        assert_eq!(
            outcome,
            Outcome::Failed,
            "un refus passager est réessayé indéfiniment"
        );
    }

    #[test]
    fn a_transient_refusal_that_gave_up_stops_promising_an_automatic_retry() {
        // **Le trou du critère 8, et il ne se voyait pas depuis le verdict.** Un refus passager
        // dit « l'envoi est réessayé automatiquement ; rien à faire », ce qui est vrai tant que
        // la file réessaie. Les tentatives épuisées, l'état passe à `failed` et la phrase reste
        // — l'utilisateur lit qu'il n'a rien à faire sur un message qui ne repartira plus
        // jamais, alors qu'il est le seul qui puisse encore le faire partir.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        for _ in 0..MAX_ATTEMPTS {
            store
                .record_attempt(
                    job.id,
                    SendState::Queued,
                    1_500,
                    Some("occupé"),
                    None,
                    false,
                )
                .unwrap();
        }
        let worn = store.outgoing(job.id).unwrap().unwrap();

        let mut transport = Scripted::failing(refusal(Stage::Recipient, 452), false);
        assert_eq!(
            deliver_one(&store, &mut transport, &worn, 2_000).unwrap(),
            Outcome::Failed
        );

        let text = store
            .outgoing(job.id)
            .unwrap()
            .unwrap()
            .last_error
            .unwrap_or_default();
        assert!(
            !text.contains("rien à faire"),
            "la phrase promet une reprise qui n'aura pas lieu : {text}"
        );
        assert!(
            !text.contains("automatiquement"),
            "la phrase promet une reprise qui n'aura pas lieu : {text}"
        );
        // Et elle doit dire ce qui reste à faire : renvoyer soi-même.
        assert!(
            text.contains("Renvoyez"),
            "la phrase ne dit pas ce qu'il reste à faire : {text}"
        );
    }

    #[test]
    fn a_transient_refusal_with_credit_left_still_promises_the_retry() {
        // Le contrôle qui empêche de « corriger » le défaut ci-dessus en retirant la promesse
        // partout. Tant que la file réessaie, le dire est ce qui évite un renvoi à la main —
        // donc un doublon.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);

        let mut transport = Scripted::failing(refusal(Stage::Recipient, 452), false);
        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::Deferred
        );

        let text = store
            .outgoing(job.id)
            .unwrap()
            .unwrap()
            .last_error
            .unwrap_or_default();
        assert!(text.contains("rien à faire"), "{text}");
    }

    #[test]
    fn an_id_that_does_not_exist_is_not_a_panic() {
        let (_dir, store, _account, _blob) = fixture();
        assert!(store.outgoing(OutboxId(4_242)).unwrap().is_none());
    }

    #[test]
    fn the_queued_size_is_the_length_of_the_stored_message() {
        // La copie dans « Envoyés » annonce cette taille au serveur (`APPEND {n}`) et abandonne
        // le dépôt si le blob ne la fait pas : elle doit être celle du blob, octet pour octet,
        // pièce jointe et texte non ASCII compris.
        let (_dir, store, account, _blob) = fixture();
        let attached: Vec<u8> = (0..70_000_u32).map(|it| (it % 251) as u8).collect();
        let piece = store.blobs().put(&attached).unwrap().hash;
        let mut draft = crate::compose::Draft::new(
            crate::compose::Address::parse("marie@exemple.fr", Some("Marie Lefèvre")).unwrap(),
            vec![crate::compose::Address::parse("jean@ailleurs.fr", None).unwrap()],
            "Réunion — ordre du jour",
            "Bonjour,\n\nvoici l'ordre du jour : café, thé, œufs.\n.\n..\n",
        );
        draft.attachments.push(crate::compose::Attachment {
            filename: "compte rendu été.pdf".to_owned(),
            mime: "application/pdf".to_owned(),
            blob: piece,
            size: attached.len() as u64,
        });

        let (id, size) = stage(&store, account, &draft, 1_000, 0).unwrap();

        let line = store.outgoing(id).unwrap().unwrap();
        let stored = store.blobs().read(line.blob).unwrap();
        assert_eq!(line.size, size);
        assert_eq!(size, stored.len() as u64);
        assert!(size > 70_000, "la pièce jointe est dans le compte");
    }

    /// Les autres essais comparent à la constante elle-même : à une seconde, ils passeraient encore, et
    /// personne n'aurait le temps d'annuler.
    #[test]
    fn a_message_sent_from_the_interface_can_be_cancelled_for_ten_seconds() {
        assert_eq!(HOLD, 10);
    }

    #[test]
    fn staging_with_a_hold_keeps_the_postman_away_for_exactly_that_long() {
        // Le câblage : `hold` en secondes chez l'appelant devient un instant dans le store, et
        // c'est la porte de `deliverable` qui l'applique. Sans ce test, une inversion de signe
        // ou un `hold` ignoré ne se verrait qu'à l'usage — et « à l'usage », ici, veut dire
        // « le message est déjà parti ».
        let (_dir, store, account, _blob) = fixture();
        let draft = crate::compose::Draft::new(
            crate::compose::Address::parse("marie@exemple.fr", None).unwrap(),
            vec![crate::compose::Address::parse("jean@ailleurs.fr", None).unwrap()],
            "bonjour",
            "un corps",
        );

        let (id, _) = stage(&store, account, &draft, 1_000, HOLD).unwrap();

        assert!(
            store.deliverable(1_000 + HOLD - 1, 10).unwrap().is_empty(),
            "une seconde avant la fin du maintien, le facteur ne doit rien voir"
        );
        let ready = store.deliverable(1_000 + HOLD, 10).unwrap();
        assert_eq!(ready.len(), 1, "à l'échéance, la ligne devient remettable");
        assert_eq!(ready[0].id, id);
    }

    #[test]
    fn a_line_changed_during_its_transfer_still_ends_in_sent() {
        // **L'écriture finale est inconditionnelle, et doit le rester.** Pendant le corps, la ligne
        // peut être montrée douteuse et « renvoyée » : elle est alors `queued`. Écrire `sent` à la
        // condition de trouver `committing` la laisserait en file, et le message qui vient de partir
        // repartirait.
        struct Meanwhile<'a>(&'a Store, SendState);
        impl Transport for Meanwhile<'_> {
            fn deliver(
                &mut self,
                job: &Outgoing,
                body: &mut dyn Read,
                frontier: &mut dyn FnMut() -> Result<()>,
            ) -> Result<()> {
                frontier()?;
                std::io::copy(body, &mut std::io::sink()).unwrap();
                self.0.commit_outgoing(job.id, self.1).unwrap();
                Ok(())
            }
        }
        for meanwhile in [SendState::Queued, SendState::Failed, SendState::Committing] {
            let (_dir, store, account, blob) = fixture();
            let job = enqueue(&store, account, blob);
            let outcome =
                deliver_one(&store, &mut Meanwhile(&store, meanwhile), &job, 2_000).unwrap();
            assert_eq!(outcome, Outcome::Sent);
            let line = store.outgoing(job.id).unwrap().unwrap();
            assert_eq!(line.state, SendState::Sent, "depuis {meanwhile:?}");
            assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());
        }
    }

    /// Un transport qui fait quelque chose juste avant la frontière, et note si le corps est lu.
    struct Before<F: FnMut(&Outgoing) -> G, G>(F, bool);

    impl<F: FnMut(&Outgoing) -> G, G> Transport for Before<F, G> {
        fn deliver(
            &mut self,
            job: &Outgoing,
            body: &mut dyn Read,
            frontier: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            let held = (self.0)(job);
            frontier()?;
            drop(held);
            self.1 = true;
            std::io::copy(body, &mut std::io::sink()).unwrap();
            Ok(())
        }
    }

    #[test]
    fn a_busy_store_at_the_frontier_postpones_instead_of_giving_up() {
        // Un import tient le verrou d'écriture au-delà des cinq secondes d'attente, juste avant le
        // corps. Le message finissait « REFUSÉ », sans bouton, dès la première fois. Le test attend
        // ces cinq secondes pour de vrai.
        let (dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let importer = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let import = |_: &Outgoing| {
            // Une transaction ne prend le verrou qu'à sa première écriture.
            let writer = importer.writer().unwrap();
            writer
                .upsert_account(AccountKind::Imap.as_str(), "autre")
                .unwrap();
            writer
        };
        let mut transport = Before(import, false);
        let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();

        assert_eq!(outcome, Outcome::Deferred);
        assert!(!transport.1, "le corps est parti sans frontière");
        let line = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(line.state, SendState::Queued);
        assert_eq!(line.retry_after, Some(2_000 + BACKOFF));
        let text = line.last_error.unwrap();
        assert!(text.contains("réessayé automatiquement"), "{text}");

        let mut next = Scripted::succeeding();
        let outcome = deliver_one(&store, &mut next, &job, 2_000 + BACKOFF).unwrap();
        assert_eq!(outcome, Outcome::Sent);
    }

    #[test]
    fn a_line_decided_by_someone_else_before_the_body_is_left_alone() {
        // Le contrôle qui borne la règle ci-dessus : la remettre en file effacerait la décision —
        // et rejouerait un `committing`.
        for decided in [SendState::Committing, SendState::Failed, SendState::Sent] {
            let (_dir, store, account, blob) = fixture();
            let job = enqueue(&store, account, blob);
            let mut transport = Before(
                |job: &Outgoing| store.commit_outgoing(job.id, decided).unwrap(),
                false,
            );
            let outcome = deliver_one(&store, &mut transport, &job, 2_000).unwrap();
            assert_eq!(outcome, Outcome::NoLongerDue, "{decided:?}");
            assert!(!transport.1);
            let line = store.outgoing(job.id).unwrap().unwrap();
            assert_eq!((line.state, line.attempts), (decided, 0));
            assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());
        }
    }

    // ------------------------------------------------------------------------------------
    // Une panne n'est pas un refus
    // ------------------------------------------------------------------------------------

    fn outage(stage: Stage) -> Error {
        Error::Network {
            stage,
            source: std::io::ErrorKind::TimedOut.into(),
        }
    }

    #[test]
    fn an_outage_never_makes_the_queue_give_up() {
        // **Une demi-heure sans réseau perdait le message.** Six essais en trente et une minutes,
        // puis `failed`, sans bouton, sous le mot « REFUSÉ » — aucun serveur n'avait rien dit.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut at = 2_000;
        let mut delays = Vec::new();
        for turn in 0..40 {
            let failure = if turn % 2 == 0 {
                outage(Stage::Greeting)
            } else {
                Error::Tls {
                    reason: "certificat du portail de la gare".to_owned(),
                }
            };
            let outcome =
                deliver_one(&store, &mut Scripted::failing(failure, false), &job, at).unwrap();
            assert_eq!(outcome, Outcome::Deferred, "abandonné au passage {turn}");
            let line = store.outgoing(job.id).unwrap().unwrap();
            assert_eq!(line.state, SendState::Queued);
            let text = line.last_error.unwrap();
            assert!(text.contains("n'est pas parti"), "{text}");
            assert!(text.contains("réessayé automatiquement"), "{text}");
            assert!(!text.contains("refus"), "aucun serveur n'a refusé : {text}");
            let due = line.retry_after.unwrap();
            delays.push(due - at);
            at = due;
        }
        assert!(
            delays.windows(2).all(|it| it[0] <= it[1]) && delays[0] < delays[3],
            "le recul doit croître : {delays:?}"
        );
        // Le réseau revient : le message part, une fois.
        let mut back = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut back, &job, at).unwrap(),
            Outcome::Sent
        );
    }

    #[test]
    fn an_outage_after_the_final_dot_still_leaves_a_doubt_and_never_leaves_again() {
        // **Le contrôle qui borne la règle ci-dessus.** Une panne sans fin d'essais ne vaut que
        // tant que rien n'est parti.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut transport = Scripted::failing(outage(Stage::Committing), true);
        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::Doubtful
        );
        let line = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(line.state, SendState::Committing);
        assert!(!line.resendable);
        assert!(line.retry_after.is_none());
        assert!(!line.last_error.unwrap().contains("automatiquement"));
        assert!(store.deliverable(i64::MAX, 10).unwrap().is_empty());
    }

    #[test]
    fn a_failed_line_offers_the_resend_unless_the_server_said_a_definite_no() {
        // Sans le bit, la coquille n'a aucun geste à offrir sur une ligne `failed` : ni renvoyer,
        // ni annuler. Il n'est retiré que là où renvoyer tel quel échouerait à coup sûr.
        let transient = |stage| refusal(stage, 451);
        let cases = [
            (transient(Stage::Greeting), true),
            (transient(Stage::Sender), true),
            (refusal(Stage::Recipient, 450), true),
            (refusal(Stage::Recipient, 471), true),
            (
                Error::Malformed {
                    stage: Some(Stage::Ehlo),
                    reason: "réponse illisible".to_owned(),
                },
                true,
            ),
            (
                Error::MissingCapability {
                    capability: "AUTH PLAIN".to_owned(),
                },
                true,
            ),
            (
                Error::InvalidHost {
                    host: "pas un hôte".to_owned(),
                },
                true,
            ),
            // Le mot de passe se répare **hors** du message, qui n'a rien à changer.
            (
                Error::AuthRefused {
                    reason: "535".to_owned(),
                },
                true,
            ),
            (refusal(Stage::Recipient, 550), false),
            (refusal(Stage::Data, 552), false),
            (Error::TooLarge { size: 2, limit: 1 }, false),
            (
                Error::Unsendable {
                    reason: "aucun destinataire".to_owned(),
                },
                false,
            ),
        ];
        for (failure, offered) in cases {
            let what = failure.to_string();
            let (_dir, store, account, blob) = fixture();
            let job = enqueue(&store, account, blob);
            for _ in 0..MAX_ATTEMPTS {
                store
                    .record_attempt(job.id, SendState::Queued, 1_500, None, None, false)
                    .unwrap();
            }
            let mut transport = Scripted::failing(failure, false);
            assert_eq!(
                deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
                Outcome::Failed,
                "{what}"
            );
            let line = store.outgoing(job.id).unwrap().unwrap();
            assert_eq!(line.resendable, offered, "{what}");
            let text = line.last_error.unwrap();
            assert!(!text.contains("automatiquement"), "{text}");
            // La phrase et le bouton disent la même chose.
            if offered {
                assert!(text.to_lowercase().contains("renvoyez"), "{text}");
            }
        }
    }

    // ------------------------------------------------------------------------------------
    // Une lecture ancienne, et deux remettants — le verrou du 2026-10-19
    // ------------------------------------------------------------------------------------

    #[test]
    fn a_line_already_sent_is_not_sent_again_from_an_old_read() {
        // Le facteur lit dix lignes d'un coup, puis les remet une à une : quand il arrive à la
        // dixième, sa lecture a des secondes, parfois des minutes. Un autre remettant a pu
        // l'envoyer entre-temps. Sans la relecture, la ligne repartait — et l'état `sent` était
        // écrasé par `sending`.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let mut first = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut first, &job, 2_000).unwrap(),
            Outcome::Sent
        );

        let mut second = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut second, &job, 2_100).unwrap(),
            Outcome::NoLongerDue
        );
        assert!(second.body.is_empty(), "le message est reparti");
        assert_eq!(
            store.outgoing(job.id).unwrap().unwrap().state,
            SendState::Sent
        );
    }

    #[test]
    fn a_line_cancelled_after_it_was_read_never_leaves() {
        // **Le défaut que la coquille rendait visible.** On envoie deux messages coup sur coup ;
        // pendant que le facteur remet le premier, on annule le second. L'annulation réussit, la
        // coquille dit « le message ne partira pas » — et le facteur l'envoyait avec sa lecture
        // d'avant : `sending` écrit sur une ligne effacée change zéro ligne, sans erreur.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        assert!(store.cancel_outgoing(job.id).unwrap());

        let mut transport = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::NoLongerDue
        );
        assert!(
            transport.body.is_empty(),
            "un message annulé est parti au transport"
        );
    }

    #[test]
    fn a_line_deferred_meanwhile_waits_its_turn() {
        // Un refus passager posé par un autre remettant après notre lecture : la ligne a un
        // recul, et notre lecture ne le connaît pas.
        let (_dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        store
            .record_attempt(
                job.id,
                SendState::Queued,
                1_500,
                Some("serveur occupé"),
                Some(5_000),
                false,
            )
            .unwrap();

        let mut transport = Scripted::succeeding();
        assert_eq!(
            deliver_one(&store, &mut transport, &job, 2_000).unwrap(),
            Outcome::NoLongerDue
        );
        assert!(transport.body.is_empty());
        // Le contrôle inverse : à l'échéance, elle part.
        let due = store.outgoing(job.id).unwrap().unwrap();
        assert_eq!(
            deliver_one(&store, &mut transport, &due, 5_000).unwrap(),
            Outcome::Sent
        );
    }

    /// Un transport qui prend son temps, et qui compte les messages qu'il a vraiment remis.
    struct Slow {
        /// Les points finaux envoyés, tous remettants confondus.
        sent: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        /// Prévenu quand la remise a commencé — verrou tenu, ligne en `sending`.
        started: Option<std::sync::mpsc::Sender<()>>,
        pause: std::time::Duration,
    }

    impl Transport for Slow {
        fn deliver(
            &mut self,
            _job: &Outgoing,
            body: &mut dyn Read,
            frontier: &mut dyn FnMut() -> Result<()>,
        ) -> Result<()> {
            std::io::copy(body, &mut std::io::sink()).map_err(|source| Error::Network {
                stage: crate::Stage::Data,
                source,
            })?;
            if let Some(started) = self.started.take() {
                started.send(()).unwrap();
            }
            std::thread::sleep(self.pause);
            frontier()?;
            self.sent.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn two_deliverers_on_one_store_send_once() {
        // **Le doublon chez le destinataire.** Deux remettants sur un même store — la coquille
        // ouverte deux fois, ou la coquille et `mail send`. Le second lit la ligne pendant que le
        // premier l'envoie : il la voit en `sending`, ce que la file a toujours lu comme « un
        // remettant mort avant le corps », et il la reprenait. Deux `DATA`.
        let (dir, store, account, blob) = fixture();
        let job = enqueue(&store, account, blob);
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let other = Store::open(&root).unwrap();
        let id = job.id;

        let sent = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (started, has_started) = std::sync::mpsc::channel();
        let first = std::thread::spawn({
            let sent = std::sync::Arc::clone(&sent);
            move || {
                let mut slow = Slow {
                    sent,
                    started: Some(started),
                    pause: std::time::Duration::from_millis(300),
                };
                deliver_one(&store, &mut slow, &job, 2_000).unwrap()
            }
        });

        has_started.recv().unwrap();
        let seen = other.outgoing(id).unwrap().unwrap();
        assert_eq!(
            seen.state,
            SendState::Sending,
            "la précondition : le second lit la ligne pendant l'envoi du premier"
        );
        let mut quick = Slow {
            sent: std::sync::Arc::clone(&sent),
            started: None,
            pause: std::time::Duration::ZERO,
        };
        let second = deliver_one(&other, &mut quick, &seen, 2_000).unwrap();

        assert_eq!(first.join().unwrap(), Outcome::Sent);
        assert_eq!(second, Outcome::NoLongerDue);
        assert_eq!(
            sent.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "deux points finaux pour une seule ligne"
        );
        drop(dir);
    }

    #[test]
    fn staging_without_a_hold_is_deliverable_at_once() {
        // Le contrôle négatif : `mail send` remet lui-même dans la foulée et passe `0`. Si le
        // maintien s'appliquait quand même, la commande ouvrirait une connexion pour une ligne
        // que la file considère comme pas encore due.
        let (_dir, store, account, _blob) = fixture();
        let draft = crate::compose::Draft::new(
            crate::compose::Address::parse("marie@exemple.fr", None).unwrap(),
            vec![crate::compose::Address::parse("jean@ailleurs.fr", None).unwrap()],
            "bonjour",
            "un corps",
        );

        let (id, _) = stage(&store, account, &draft, 1_000, 0).unwrap();
        let ready = store.deliverable(1_000, 10).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].id, id);
    }
}
