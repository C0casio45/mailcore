//! La poussée des déplacements : ce que `Store::request_moves` a mis en file, dit au serveur.
//!
//! La conception est `docs/design-deplacement.md` ; ce module en est l'algorithme, par dossier
//! source. Quatre règles le tiennent, et chacune a son test dans `tests/deplacement.rs` :
//!
//! - **jamais une purge de boîte.** `EXPUNGE` et `CLOSE` purgent tout ce qui porte `\Deleted`,
//!   y compris ce qu'un autre client y a marqué — Thunderbird tourne en parallèle sur les mêmes
//!   comptes. Le déplacement passe par `UID MOVE` ; à défaut par `UID COPY`, `\Deleted` sur
//!   **nos** UID, puis `UID EXPUNGE` sur **nos** UID, qui demande `UIDPLUS`. Ni l'un ni l'autre :
//!   refus, avant toute commande. Le client n'a d'ailleurs aucune méthode pour les deux autres ;
//! - **une ligne ne part que sous sa validité**, comparée à celle que le `SELECT` rend avant toute
//!   écriture — l'ordre corrigé le 2026-10-19 pour `\Seen`, d'emblée ici ;
//! - **un état incertain se tranche en demandant au serveur, jamais en refaisant.** Chaque
//!   transition vers `moving` ou `copying` est validée avant la commande qu'elle décrit ; une
//!   coupure laisse donc un faux « peut-être parti », jamais un faux « rien n'est parti ». La
//!   reprise regarde si la source a encore la copie, et cherche par contenu dans la cible une
//!   copie dont la réponse s'est perdue : **un second `COPY` ne part jamais avant cette
//!   question** ;
//! - **ni un `OK` ni un état local ne remplacent la question** — la relecture du 2026-12-04. Une
//!   ligne `copied` revérifie sa copie dans la cible avant chaque purge, et une copie disparue
//!   rend la ligne à `pending`, la marque de la source retirée d'abord. Un `OK` à `UID MOVE` ou à
//!   `UID EXPUNGE` est suivi d'une question de présence ; seul ce que le `COPYUID` cite se purge.
//!   `[READ-ONLY]` et le `\Deleted` d'un autre client sont des refus avant toute écriture ;
//! - **une copie qu'on ne retrouve pas n'est pas une copie absente** — la relecture suivante du
//!   même jour. Seul un UID de copie qui a disparu de la cible, sous la validité qu'elle annonce,
//!   dit l'absence ; une recherche par contenu qui ne trouve rien laisse la ligne **attendre**,
//!   sans purge ni nouvelle copie, et l'utilisateur peut l'annuler. La recopier faisait un doublon
//!   par passage chez un serveur dont la taille annoncée ment.
//!
//! ## Seul un refus tranche
//!
//! Une réponse `NO` ou `BAD` à `UID COPY` n'a rien laissé — la RFC 3501 §6.4.7 oblige un `COPY`
//! refusé à rendre la cible dans son état d'avant : la ligne est `refused`. Un `MOVE`, lui, n'est
//! atomique que par message (RFC 6851 §3.3) : après son `NO`, la présence se redemande, et seuls
//! les UID encore là sont `refused`. Toute autre erreur — coupure, réponse illisible, fin de flux — laisse
//! **inconnu** ce que le serveur a exécuté : les lignes restent dans leur état et le passage
//! s'arrête, rendu à l'appelant. Le prochain demandera. Voir [`crate::Error::is_refusal`] : se
//! fier au type d'erreur réseau serait faux d'un système à l'autre.
//!
//! ## Ce que le journal dit
//!
//! Des numéros — dossier, nombre de lignes —, jamais un nom de dossier, un sujet ni la phrase du
//! serveur, qui peut citer le nom d'une boîte (`docs/PRIVACY.md` §8). La phrase va dans la ligne
//! (`last_error`), que `mail move --pending` affiche à son propriétaire.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use mailcore::store::filters::emptied_by_the_provider;
use mailcore::store::moves::{CopiedAs, Move, MoveState, MoveTarget, Witness};
use mailcore::{AccountId, BlobHash, FolderId, Store};

use crate::client::Client;
use crate::error::{Error, Result};
use crate::sync::Discovered;

/// Le plus de lignes par commande. La moisson en prend autant : un ensemble d'UID se compresse
/// en plages, mais un dossier de dix mille messages éparpillés ferait une ligne de commande que
/// certains serveurs refusent.
const BATCH: usize = 100;

// Ces phrases vont autant à un écran qu'à un terminal : aucune ne cite d'option de commande.
// `mail move` ajoute la sienne (`commands::moves::for_terminal`).

/// Ni `MOVE` ni `UIDPLUS` : la seule façon de retirer de la source serait une purge de boîte.
pub const NO_EXTENSION: &str = "le serveur n'annonce ni MOVE ni UIDPLUS : déplacer demanderait une \
     purge qui emporterait aussi les messages qu'un autre client a marqués supprimés. Rien n'a été \
     touché.";

/// La cible n'existe pas chez le serveur, et le geste n'a pas demandé de la créer.
pub const NO_TARGET: &str = "le dossier n'existe pas sur le serveur, et le geste ne demandait pas de le créer. Rien n'a été \
     touché.";

/// La cible connue du store n'est plus dans le `LIST` du passage.
pub const TARGET_GONE: &str = "le dossier cible n'est plus annoncé par le serveur ; choisissez-en \
     un autre, ou créez-le de nouveau. Rien n'a été touché.";

/// Gmail : sortir de « Tous les messages » autrement que vers la corbeille.
pub const GMAIL_FROM_ALL: &str = "Gmail : un message ne sort de « Tous les messages » que vers la \
     corbeille (docs/design-deplacement.md, Gmail). Rien n'a été touché.";

/// Gmail : une cible qui est une vue et non un rangement.
pub const GMAIL_VIEW: &str = "Gmail : « Tous les messages », « Suivis » et « Importants » sont des \
     vues, pas des dossiers (docs/design-deplacement.md, Gmail). Rien n'a été touché.";

/// Gmail sans `MOVE` : le repli y purgerait selon un réglage du compte qu'on ne lit pas.
pub const GMAIL_NO_MOVE: &str = "Gmail n'annonce pas MOVE sur ce compte : la copie puis la purge y \
     suivraient un réglage du compte que mailcore ne lit pas (docs/design-deplacement.md, Gmail). \
     Rien n'a été touché.";

/// Le serveur a ouvert la source en `[READ-ONLY]` : rien ne peut en sortir.
pub const READ_ONLY: &str = "le serveur n'ouvre le dossier source qu'en lecture seule \
     ([READ-ONLY]) : ce compte ne peut rien en retirer. Rien n'a été touché.";

/// La même, pour une ligne déjà prise : elle a peut-être écrit, elle attend.
const READ_ONLY_TAKEN: &str = "le serveur n'ouvre plus le dossier source qu'en lecture seule \
     ([READ-ONLY]) : le déplacement attend qu'il l'ouvre de nouveau en écriture.";

/// La copie source porte un `\Deleted` qui n'est pas le nôtre.
pub const MARKED_DELETED: &str = "ce message est marqué supprimé par un autre client, sans être \
     purgé : le déplacer emporterait la marque, et la cible le perdrait à la première purge. \
     Retirez la marque dans ce client, puis relancez le déplacement. Rien n'a été touché.";

/// La cible, une fois résolue, est le dossier source.
pub const SAME_AS_SOURCE: &str =
    "la cible est le dossier source : rien à déplacer. Rien n'a été touché.";

/// La copie d'une ligne `copied` a disparu de la cible entre deux passages.
const COPY_VANISHED: &str = "la copie faite dans la cible a disparu — supprimée par un autre \
     client ? La source a été laissée intacte, et le déplacement repart du début.";

/// Une ligne `copied` dont la copie n'a pas pu être cherchée dans la cible.
pub const COPY_UNVERIFIED: &str = "la copie faite dans la cible n'a pas pu être vérifiée — la cible \
     n'annonce pas de validité, ou le store n'a plus le contenu du message : la source n'est ni \
     purgée ni recopiée, le passage suivant redemandera. Annuler le déplacement rend le message à la \
     source ; une copie peut alors rester dans la cible.";

/// Une ligne `copied` dont la copie n'a été retrouvée ni par son UID, ni par sa taille et son
/// contenu, ni par son `Message-ID`.
pub const COPY_NOT_FOUND: &str = "le serveur n'a pas dit où il a copié ce message, et la cible \
     n'en montre aucune copie identique — ni par la taille, ni par le Message-ID : elle y est \
     peut-être sous une forme qu'on ne reconnaît pas. La source n'est ni purgée ni recopiée ; le \
     passage suivant cherchera encore. Annuler le déplacement rend le message à la source ; une copie \
     peut alors rester dans la cible.";

/// Le plus de candidats qu'une recherche par `Message-ID` télécharge pour une ligne. Les plus
/// récents : une copie faite par nous est la dernière arrivée. Un serveur qui en rendrait des
/// centaines ne fait pas télécharger un dossier entier.
const MESSAGE_ID_CANDIDATES: usize = 16;

/// `OK` à `UID MOVE`, et la source a encore la copie.
const MOVE_SAID_OK: &str = "le serveur a répondu OK au déplacement, mais la source a encore le \
     message : le passage suivant redemandera.";

/// `OK` à `UID EXPUNGE`, et la source a encore la copie.
const PURGE_SAID_OK: &str = "le serveur a répondu OK à la purge, mais la source a encore le \
     message — un autre client a peut-être retiré la marque : le passage suivant la refera.";

/// Un `COPYUID` qui ne cite pas l'UID d'une ligne.
const COPY_UNSAID: &str = "le serveur n'a pas cité ce message dans le COPYUID de la copie : le \
     passage suivant le cherchera dans la cible avant d'en refaire une.";

/// Ce qu'un passage a fait pour un dossier source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovesReport {
    /// Lignes terminées : la source n'a plus la copie.
    pub finished: usize,
    /// Lignes closes sans que rien ait été envoyé : la source n'avait déjà plus la copie. Un autre
    /// client l'a déplacée ou supprimée, et rien ne dit qu'elle est dans la cible demandée.
    pub elsewhere: usize,
    /// Lignes refusées, avant toute écriture chez le serveur.
    pub refused: usize,
    /// Lignes laissées dans leur état, une erreur rangée : une purge refusée, une validité
    /// changée, une cible à créer qui n'a pas pu l'être.
    pub waiting: usize,
    /// Vrai si un autre pousseur tenait le verrou : rien n'a été tenté.
    pub locked: bool,
    /// Dossiers créés chez le serveur pour un `--create`. Le `LIST` du passage ne les connaissait
    /// pas : l'appelant redécouvre, sans quoi la cible ne serait moissonnée qu'au passage suivant
    /// — et le message, sorti de la source, ne serait nulle part dans la liste d'ici là.
    pub created: usize,
}

impl MovesReport {
    fn add(&mut self, other: &Self) {
        self.finished += other.finished;
        self.elsewhere += other.elsewhere;
        self.refused += other.refused;
        self.waiting += other.waiting;
        self.locked |= other.locked;
        self.created += other.created;
    }
}

/// Pousse les déplacements de tous les dossiers sources qui en ont, sous **un** verrou.
///
/// C'est le pré-passage de [`crate::sync_account_over`] : après `discover` et `enable`, avant
/// `LIST-STATUS`, pour que l'instantané voie la source amputée et la cible garnie. `\Seen` part
/// d'abord, dossier par dossier, pour que le drapeau voyage avec le message.
///
/// Un dossier dont la poussée échoue sur un refus continue ; une erreur qui laisse inconnu ce que
/// le serveur a fait arrête **tout** le pré-passage — la connexion n'est plus sûre.
///
/// # Errors
///
/// [`Error::Store`] si la file est illisible ; toute erreur du serveur qui n'est pas un refus.
pub fn push_account<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    folders: &[Discovered],
) -> Result<MovesReport> {
    let mut report = MovesReport::default();
    let mut sources: Vec<&Discovered> = Vec::new();
    for folder in folders {
        if store.has_moves(folder.folder, now())? {
            sources.push(folder);
        }
    }
    if sources.is_empty() {
        return Ok(report);
    }
    // **Sans attendre** : déjà pris, l'autre pousseur fait le travail — la coquille et
    // `mail move` sur le même store. Deux `UID COPY` du même message feraient deux copies.
    let Some(_lock) = store.lock_moves()? else {
        tracing::info!(
            account = account.0,
            "un autre pousseur tient le verrou : les déplacements attendent le passage suivant"
        );
        report.locked = true;
        return Ok(report);
    };
    // Les dossiers créés par ce passage, par chemin demandé. **Un seul `CREATE` par chemin** : le
    // `LIST` du passage ne connaît pas un dossier que la source précédente vient de créer, et un
    // second `CREATE` y est un refus chez un serveur qui ne dit pas `[ALREADYEXISTS]`.
    let mut created: HashMap<String, FolderId> = HashMap::new();
    for source in sources {
        crate::sync::push_seen(client, store, source.folder, &source.remote_name)?;
        match push_folder(client, store, account, source, folders, &mut created) {
            Ok(one) => report.add(&one),
            // Un refus qui remonte jusqu'ici est celui d'une **lecture** — la présence, l'`EXAMINE`
            // d'une cible pendant une reprise : chaque commande d'écriture range le sien. Il n'a
            // rien décidé ; les lignes attendent dans leur état, et la moisson continue. Le laisser
            // remonter arrêterait la synchronisation de tout le compte, à chaque passage, pour une
            // ligne `copying` que rien ne peut annuler.
            Err(error) if error.is_refusal() => {
                let rows = store.moves_in(source.folder, now())?;
                let noted = store.note_move_errors(
                    &rows,
                    &server_said("relire l'état du déplacement", &error),
                    now(),
                )?;
                report.waiting += noted;
                tracing::warn!(
                    folder = source.folder.0,
                    lignes = noted,
                    "lecture refusée pendant la poussée : les déplacements attendent"
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(report)
}

/// Les capacités qui décident du chemin, relues après authentification.
#[derive(Debug, Clone, Copy)]
struct Can {
    move_ext: bool,
    uidplus: bool,
    gmail: bool,
}

/// L'algorithme pour un dossier source — sous le verrou, que l'appelant tient.
fn push_folder<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    source: &Discovered,
    folders: &[Discovered],
    created: &mut HashMap<String, FolderId>,
) -> Result<MovesReport> {
    let mut report = MovesReport::default();
    let can = Can {
        move_ext: client.has("MOVE"),
        uidplus: client.has("UIDPLUS"),
        gmail: client.has("X-GM-EXT-1"),
    };
    let now = now();
    // Relues **sous le verrou** : le lot d'avant le verrou est une lecture ancienne.
    let rows = store.moves_in(source.folder, now)?;
    if rows.is_empty() {
        return Ok(report);
    }

    // --- 0. les refus qui ne demandent aucune commande, avant le `SELECT` et tout `CREATE` ---
    let mut live = Vec::with_capacity(rows.len());
    let mut refusals: Vec<(Move, &'static str)> = Vec::new();
    for row in rows {
        match refusal_without_command(&row, can, source, folders) {
            Some(reason) if row.state == MoveState::Pending => refusals.push((row, reason)),
            // Une ligne prise ne se refuse pas sans réponse du serveur : elle a peut-être vu sa
            // commande partir. `NO_EXTENSION` sur une ligne `copied` — un serveur qui a perdu
            // `UIDPLUS` — l'arrête à la purge, plus bas.
            _ => live.push(row),
        }
    }
    report.refused += refuse_grouped(store, &refusals, now)?;
    if live.is_empty() {
        return Ok(report);
    }

    // --- 1 et 2. le droit d'écrire, au dernier moment, et sous la validité connue ---
    let Some(validity) = select_source(client, store, source, &live, now, &mut report)? else {
        return Ok(report);
    };
    let (live, stale): (Vec<Move>, Vec<Move>) =
        live.into_iter().partition(|it| it.uidvalidity == validity);
    if !stale.is_empty() {
        // Des lignes d'une ancienne numérotation dans un dossier dont le store a la nouvelle :
        // la moisson les a déjà reposées, ou va le faire. Elles attendent, sans commande.
        report.waiting += stale.len();
    }

    // --- 3. présence : un UID absent est déjà parti, par nous avant une coupure ou par un
    // autre client. La source ne l'a plus ; la ligne se termine sans commande. Les drapeaux
    // viennent avec : `\Deleted` décide plus bas. ---
    let Presence {
        mut marked,
        unsure: silent,
    } = present_copies(client, &live)?;
    // Une copie dont le serveur ne parle pas mais qu'il n'a pas perdue : ses drapeaux sont
    // inconnus, donc rien ne part. Sa ligne attend.
    let (doubtful, live): (Vec<Move>, Vec<Move>) =
        live.into_iter().partition(|it| silent.contains(&it.uid));
    report.waiting += doubtful.len();
    let (live, gone): (Vec<Move>, Vec<Move>) = live
        .into_iter()
        .partition(|it| marked.contains_key(&it.uid));
    // Une ligne jamais prise n'a rien envoyé : si sa copie n'est plus là, ce n'est pas nous. Elle se
    // ferme — ne rien refaire est le bon choix —, mais le bilan n'annonce pas un déplacement.
    let (elsewhere, ours): (Vec<Move>, Vec<Move>) = gone
        .iter()
        .cloned()
        .partition(|it| it.state == MoveState::Pending);
    report.finished += store.finish_moves(source.folder, &ours, &HashMap::new())?;
    report.elsewhere += store.finish_moves(source.folder, &elsewhere, &HashMap::new())?;
    if !gone.is_empty() {
        tracing::info!(
            folder = source.folder.0,
            lignes = gone.len(),
            "déplacements déjà faits : la source n'a plus ces copies"
        );
    }

    // --- 3 bis. ce que la cible a. Un `copying` : la copie a-t-elle eu lieu ? Un `copied` d'un
    // passage précédent : la copie y est-elle **encore** ? On demande avant de refaire, et avant
    // de purger. ---
    let mut held: HashSet<i64> = HashSet::new();
    let asked: Vec<&Move> = live
        .iter()
        .filter(|it| matches!(it.state, MoveState::Copying | MoveState::Copied))
        .collect();
    if !asked.is_empty() {
        let Located { found, unknown } = locate_copies(client, store, &asked, folders)?;
        let recovered: Vec<(mailcore::store::moves::MoveId, Option<CopiedAs>)> = asked
            .iter()
            .filter(|it| it.state == MoveState::Copying)
            .filter_map(|it| found.get(&it.id.0).map(|copy| (it.id, Some(*copy))))
            .collect();
        store.mark_copied(&recovered, now)?;
        // **Une copie retrouvée reçoit son UID avant toute purge.** Une ligne `copied` sans UID de
        // copie s'annule ; l'écrire ici, dans le `WHERE` de `confirm_copies`, tranche la course
        // avec une annulation : une ligne annulée ne se confirme pas, donc ne se purge pas, et
        // une ligne sans UID ne porte jamais notre marque. La relecture plus bas ne garde que ce
        // qui a été confirmé.
        let retrieved: Vec<(Move, CopiedAs)> = asked
            .iter()
            .filter(|it| it.state == MoveState::Copied)
            .filter_map(|it| {
                found
                    .get(&it.id.0)
                    .filter(|copy| it.copied != Some(**copy))
                    .map(|copy| ((*it).clone(), *copy))
            })
            .collect();
        store.confirm_copies(&retrieved, now)?;
        // La recherche a ouvert les cibles : la source se rouvre, et sa validité se relit — elle
        // a pu changer pendant ce temps, et rien ne part sous une autre.
        let Some(again) = select_source(client, store, source, &live, now, &mut report)? else {
            return Ok(report);
        };
        if again != validity {
            report.waiting += live.len();
            return Ok(report);
        }
        let (unsure, vanished): (Vec<Move>, Vec<Move>) = asked
            .iter()
            .filter(|it| it.state == MoveState::Copied && !found.contains_key(&it.id.0))
            .map(|it| (*it).clone())
            .partition(|it| unknown.contains_key(&it.id.0));
        // **Ni trouvée ni dite absente : on ne sait pas.** Ni purge, qui pourrait effacer le seul
        // exemplaire, ni retour à `pending`, qui referait une copie sur une absence supposée — un
        // doublon de plus à chaque passage, chez un serveur dont la taille annoncée ment.
        if !unsure.is_empty() {
            report.waiting +=
                hold_unknown(client, store, source, &unsure, &unknown, &mut marked, now)?;
            held.extend(unsure.iter().map(|it| it.id.0));
        }
        let kept = release_vanished(client, store, source, &vanished, &mut marked, now)?;
        report.waiting += kept.len();
        held.extend(kept);
    }
    // Relues : la reprise a pu passer des lignes à `copied`, la vérification les rendre à
    // `pending`, et la prise ne prend une ligne que telle qu'elle a été lue.
    let live = reread(store, source.folder, &live)?;

    // --- 4 et 5. la cible, puis le transfert ---
    let (to_purge, to_transfer): (Vec<Move>, Vec<Move>) = live
        .into_iter()
        .partition(|it| it.state == MoveState::Copied);
    let mut to_purge: Vec<Move> = to_purge
        .into_iter()
        .filter(|it| !held.contains(&it.id.0))
        .collect();
    // **Un message qu'un autre client a marqué supprimé ne part pas.** `MOVE` et `COPY` gardent
    // les drapeaux : la copie arriverait `\Deleted` dans la cible, que la première purge de
    // n'importe quel client viderait. Le geste le refuse quand la moisson l'a vu ; ceci couvre la
    // marque posée depuis. Jamais sur une ligne `copied` : là, la marque est la nôtre.
    let (carrying, to_transfer): (Vec<Move>, Vec<Move>) = to_transfer
        .into_iter()
        .partition(|it| marked.get(&it.uid).copied().unwrap_or(false));
    if !carrying.is_empty() {
        tracing::warn!(
            folder = source.folder.0,
            lignes = carrying.len(),
            "messages marqués supprimés par un autre client : ils ne partent pas"
        );
        refuse_or_note(store, &carrying, MARKED_DELETED, now, &mut report)?;
    }
    if !to_transfer.is_empty()
        && let Some(reason) = no_path(can)
    {
        // Des lignes prises sous un serveur qui annonçait une extension et ne l'annonce plus. Les
        // `pending` sont déjà refusées ; celles-ci attendent, sans `COPY` qui resterait à purger.
        store.note_move_errors(&to_transfer, reason, now)?;
        report.waiting += to_transfer.len();
    } else if !to_transfer.is_empty() {
        let to_transfer = ensure_targets(
            client,
            store,
            account,
            source,
            folders,
            to_transfer,
            created,
            &mut report,
        )?;
        for (target, rows) in group_by_target(to_transfer) {
            for chunk in rows.chunks(BATCH) {
                let one = if can.move_ext {
                    transfer_by_move(client, store, source, &target, chunk, now)?
                } else {
                    let (one, copied) = transfer_by_copy(client, store, &target, chunk, now)?;
                    to_purge.extend(copied);
                    one
                };
                report.add(&one);
            }
        }
    }

    // --- la purge de nos seuls UID, pour les lignes copiées ---
    if !to_purge.is_empty() {
        let one = purge(client, store, source, &to_purge, can, now)?;
        report.add(&one);
    }

    tracing::info!(
        folder = source.folder.0,
        termines = report.finished,
        partis_ailleurs = report.elsewhere,
        refuses = report.refused,
        en_attente = report.waiting,
        "déplacements poussés"
    );
    Ok(report)
}

/// La raison de refuser une ligne **sans rien demander au serveur**, s'il y en a une.
fn refusal_without_command(
    row: &Move,
    can: Can,
    source: &Discovered,
    folders: &[Discovered],
) -> Option<&'static str> {
    if let Some(reason) = no_path(can) {
        return Some(reason);
    }
    // Le rôle de la cible a pu changer depuis la mise en file, et la découverte de ce passage
    // vient de le relire : un filtre ne range pas dans ce que le fournisseur vide.
    if let (Some(_), MoveTarget::Folder(id)) = (row.filter, &row.target)
        && let Some(target) = folders.iter().find(|it| it.folder == *id)
        && let Some(reason) = emptied_by_the_provider(target.kind)
    {
        return Some(reason);
    }
    if can.gmail {
        // **Les attributs du `LIST` du passage**, pas `folders.kind` : un rôle deviné sur un nom
        // ne vaut pas une déclaration du serveur, et `\Flagged` ou `\Important` n'ont pas de
        // rôle dans le store.
        // Un chemin à créer que le `LIST` annonce déjà est ce dossier-là, attributs compris.
        let target = match &row.target {
            MoveTarget::Folder(id) => folders.iter().find(|it| it.folder == *id),
            MoveTarget::Create(path) => folders.iter().find(|it| it.path == *path),
        };
        let to_trash = target.is_some_and(|it| has_attribute(it, "\\Trash"));
        if has_attribute(source, "\\All") && !to_trash {
            return Some(GMAIL_FROM_ALL);
        }
        if target.is_some_and(|it| {
            ["\\All", "\\Flagged", "\\Important"]
                .iter()
                .any(|attribute| has_attribute(it, attribute))
        }) {
            return Some(GMAIL_VIEW);
        }
    }
    None
}

/// Aucun chemin sûr pour transférer : ni `MOVE` ni `UIDPLUS`, ou Gmail sans `MOVE`.
///
/// **Gmail : jamais le repli.** Sa purge suit un réglage du compte — archiver, corbeille, supprimer
/// définitivement — que rien ne lit ; un `UID EXPUNGE` y aurait un effet qu'on ne connaît pas.
const fn no_path(can: Can) -> Option<&'static str> {
    if !can.move_ext && !can.uidplus {
        Some(NO_EXTENSION)
    } else if can.gmail && !can.move_ext {
        Some(GMAIL_NO_MOVE)
    } else {
        None
    }
}

fn has_attribute(folder: &Discovered, attribute: &str) -> bool {
    folder
        .attributes
        .iter()
        .any(|it| it.eq_ignore_ascii_case(attribute))
}

/// Refuse des lignes `pending`, groupées par phrase. Rend le nombre refusé.
fn refuse_grouped(store: &Store, refusals: &[(Move, &str)], now: i64) -> Result<usize> {
    let mut by_reason: HashMap<&str, Vec<Move>> = HashMap::new();
    for (row, reason) in refusals {
        by_reason.entry(reason).or_default().push(row.clone());
    }
    let mut refused = 0;
    for (reason, rows) in by_reason {
        refused += store.refuse_moves(&rows, reason, now)?;
    }
    if refused > 0 {
        tracing::info!(
            lignes = refused,
            "déplacements refusés avant toute commande"
        );
    }
    Ok(refused)
}

/// `SELECT` de la source, et la validité qu'elle doit avoir : celle du store. `None` si rien ne
/// doit partir — refus d'ouvrir en écriture, validité changée ou inconnue —, l'erreur rangée.
fn select_source<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    source: &Discovered,
    rows: &[Move],
    now: i64,
    report: &mut MovesReport,
) -> Result<Option<u32>> {
    let selected = match client.select(&source.remote_name) {
        Ok(selected) => selected,
        Err(error) if error.is_refusal() => {
            tracing::warn!(
                folder = source.folder.0,
                lignes = rows.len(),
                "dossier source non ouvrable en écriture : les déplacements attendent"
            );
            store.note_move_errors(rows, &server_said("ouvrir le dossier source", &error), now)?;
            report.waiting += rows.len();
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // **Une ligne désigne une copie par son UID, et un UID ne vaut que sous sa validité.** Un
    // dossier renuméroté a donné ce numéro à un autre message : rien ne part, et la moisson qui
    // suit voit la renumérotation et repose les lignes par message.
    let known = store.sync_state(source.folder)?.uidvalidity;
    match (known, selected.uidvalidity) {
        // **`[READ-ONLY]` : le serveur dit d'avance que rien n'en sortira.** Sans ce refus, la
        // copie partait, la purge était refusée, et la cible gardait un double que rien ne
        // termine. Avant toute écriture, donc un refus : la ligne réapparaît dans la source.
        (Some(known), Some(announced)) if known == announced && selected.read_only => {
            tracing::warn!(
                folder = source.folder.0,
                lignes = rows.len(),
                "dossier source ouvert en lecture seule : rien n'en sort"
            );
            // Une ligne déjà prise a peut-être écrit : elle attend, avec une phrase qui ne dit
            // pas « rien n'a été touché ».
            let (pending, taken): (Vec<Move>, Vec<Move>) = rows
                .iter()
                .cloned()
                .partition(|it| it.state == MoveState::Pending);
            report.refused += store.refuse_moves(&pending, READ_ONLY, now)?;
            report.waiting += store.note_move_errors(&taken, READ_ONLY_TAKEN, now)?;
            Ok(None)
        }
        (Some(known), Some(announced)) if known == announced => Ok(Some(announced)),
        _ => {
            tracing::warn!(
                folder = source.folder.0,
                ?known,
                announced = ?selected.uidvalidity,
                lignes = rows.len(),
                "validité des UID changée ou inconnue : les déplacements attendent la nouvelle \
                 numérotation"
            );
            report.waiting += rows.len();
            Ok(None)
        }
    }
}

/// Ce que la source dit des copies demandées.
struct Presence {
    /// Celles qu'elle a encore, et si elles portent `\Deleted`.
    marked: HashMap<u32, bool>,
    /// Celles que le `FETCH` a tues et que la recherche ne dit pas parties.
    unsure: HashSet<u32>,
}

impl Presence {
    /// Vrai si la copie n'est pas **démontrée** partie.
    fn has(&self, uid: u32) -> bool {
        self.marked.contains_key(&uid) || self.unsure.contains(&uid)
    }
}

/// Les UID que la source a encore, parmi ceux des lignes, et pour chacun s'il porte `\Deleted`.
/// `UID FETCH (UID FLAGS)` ne rend que ceux qui existent, et ne dépend pas de la façon dont un
/// serveur répond à un `MOVE` sur un absent. `FLAGS` ne pose pas `\Seen`.
///
/// ## Un silence n'est pas une disparition
///
/// Conclure « la source n'a plus cet UID » termine la ligne et **oublie la copie** : un message
/// que le serveur a seulement omis de sa réponse disparaissait de l'application. Une seconde
/// question, d'une autre forme, confirme l'absence ; un serveur qui la refuse ne la confirme pas.
fn present_copies<S: Read + Write>(client: &mut Client<S>, rows: &[Move]) -> Result<Presence> {
    let mut marked = HashMap::new();
    let mut unsure = HashSet::new();
    let uids: Vec<u32> = rows.iter().map(|it| it.uid).collect();
    for chunk in uids.chunks(BATCH) {
        let Some(set) = crate::sync::uid_set(chunk) else {
            continue;
        };
        for fetched in client.uid_fetch(&set, "UID FLAGS")? {
            marked.insert(fetched.uid, marked_deleted(&fetched));
        }
        let silent: Vec<u32> = chunk
            .iter()
            .copied()
            .filter(|uid| !marked.contains_key(uid))
            .collect();
        match client.uid_search_present(&silent) {
            Ok(there) => unsure.extend(there),
            Err(error) if error.is_refusal() => unsure.extend(silent),
            Err(error) => return Err(error),
        }
    }
    // Un serveur peut rendre plus que demandé (`n:*`, RFC 3501 §9) : on ne garde que les nôtres.
    marked.retain(|uid, _| uids.contains(uid));
    if !unsure.is_empty() {
        tracing::warn!(
            copies = unsure.len(),
            "copies tues par le serveur et non parties : leurs déplacements attendent"
        );
    }
    Ok(Presence { marked, unsure })
}

/// Cherche dans la cible la copie de lignes `copying` — la réponse au `COPY` s'est perdue — et
/// `copied` d'un passage précédent — la copie y est-elle **encore** ?
///
/// ## Pourquoi `copied` se revérifie
///
/// `copied` a longtemps voulu dire « une copie existe dans la cible », et la purge suivait sans
/// redemander. Entre deux passages — une purge refusée, une coupure —, un autre client peut
/// supprimer cette copie, ou le dossier entier : la purge effaçait alors le seul exemplaire. La
/// question coûte un `EXAMINE` et un `UID FETCH` par cible, une fois par purge en retard.
///
/// ## Par UID quand le serveur l'a dit, par contenu sinon
///
/// Une ligne dont le `COPYUID` est sous la validité que la cible annonce se vérifie par son UID :
/// un UID n'est jamais réattribué sous une même validité, donc un UID présent est notre copie.
/// Les autres se cherchent **par contenu** : sous la validité du témoin, les seuls UID à partir
/// de l'`UIDNEXT` d'avant la copie ; sous une autre, tout le dossier. Les tailles d'abord
/// (`RFC822.SIZE`), puis `BODY.PEEK[]` des seules tailles égales — `PEEK`, pour ne pas marquer lue
/// la copie qu'on vérifie —, hachées et comparées au contenu du message. La copie trouvée n'a pas
/// à être **la nôtre** : la propriété est « au moins une copie dans la cible », et une copie
/// identique déjà là la satisfait. C'est l'adressage par contenu appliqué à la reprise.
///
/// ## Une copie marquée `\Deleted` n'est pas une copie
///
/// Un autre client qui supprime le double de la cible en mode « marquer comme supprimé » y pose
/// `\Deleted` sans purger. Compter cette copie aurait fait purger la source — et la purge suivante
/// de cet autre client emportait le dernier exemplaire. Elle n'est donc pas comptée. Désignée par
/// son UID, la ligne est rendue à `pending`, la marque de la source retirée, et une copie propre
/// est refaite ; cherchée par contenu, elle n'est pas trouvée, donc attend.
///
/// ## Par `Message-ID` quand la taille ne désigne rien
///
/// La taille que le serveur annonce (`RFC822.SIZE`) n'est pas toujours la longueur qu'il rend :
/// un serveur qui compte ses fins de ligne autrement ne montrait jamais la copie au filtre par
/// taille. Une ligne que ce filtre ne trouve pas est donc cherchée par son `Message-ID`
/// (`UID SEARCH HEADER`) dans **toute** la cible, quand le message en a un qui tient dans une
/// chaîne citée. Ce que le serveur rend n'est qu'une liste de **candidats** — la RFC compare par
/// sous-chaîne —, et **seuls les mêmes octets font une copie** : chaque candidat non marqué
/// `\Deleted` est lu en `BODY.PEEK[]` et haché. Un message de même `Message-ID` aux octets
/// différents — le même courrier reçu par une liste, un renvoi, un brouillon — n'est pas notre
/// copie : purger la source sur sa foi laisserait chez le serveur un autre message que celui qu'on
/// range. La ligne attend, et l'utilisateur peut l'annuler.
///
/// ## Ce qui est décisif, et ce qui ne l'est pas
///
/// Rend, par numéro de ligne, la copie trouvée, et les lignes **inconnues** avec leur phrase. Une
/// ligne qui n'est dans aucun des deux a une réponse du serveur **décisive** qui dit l'absence :
/// la cible n'est plus annoncée, ou l'UID de la copie, sous la validité que la cible annonce, n'y
/// est plus ou y est marqué. Tout le reste est inconnu : une cible sans `UIDVALIDITY`, un message
/// dont le store n'a plus le contenu, et — depuis la relecture du 2026-12-04 — **une recherche
/// par contenu qui n'a rien trouvé**. Ni la taille ni le `Message-ID` ne prouvent une absence :
/// le premier peut mentir, le second manquer. Pour un `copied`, l'appelant ne purge pas, et ne
/// rend la ligne à `pending` — donc ne recopie — que sur une absence décisive. L'erreur possible
/// est une ligne qui attend, jamais un doublon par passage ni une perte.
fn locate_copies<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    rows: &[&Move],
    folders: &[Discovered],
) -> Result<Located> {
    let mut found = HashMap::new();
    let mut unknown: HashMap<i64, &'static str> = HashMap::new();
    let mut by_target: HashMap<FolderId, Vec<&Move>> = HashMap::new();
    for row in rows {
        if let MoveTarget::Folder(target) = row.target {
            by_target.entry(target).or_default().push(row);
        }
    }
    for (target, rows) in by_target {
        let Some(listed) = folders.iter().find(|it| it.folder == target) else {
            // La cible a disparu du `LIST` : la copie, s'il y en a eu une, est partie avec. Une
            // réponse décisive.
            continue;
        };
        let examined = client.examine(&listed.remote_name)?;
        let Some(validity) = examined.uidvalidity else {
            unknown.extend(rows.iter().map(|it| (it.id.0, COPY_UNVERIFIED)));
            continue;
        };
        // Par UID, ce que le `COPYUID` a dit sous la validité d'aujourd'hui.
        let (by_uid, rows): (Vec<&Move>, Vec<&Move>) = rows
            .into_iter()
            .partition(|it| it.copied.is_some_and(|copy| copy.uidvalidity == validity));
        let named: Vec<u32> = by_uid
            .iter()
            .filter_map(|it| it.copied.map(|copy| copy.uid))
            .collect();
        let mut there = HashSet::new();
        for chunk in named.chunks(BATCH) {
            let Some(set) = crate::sync::uid_set(chunk) else {
                continue;
            };
            there.extend(
                client
                    .uid_fetch(&set, "UID FLAGS")?
                    .into_iter()
                    .filter(|it| !marked_deleted(it))
                    .map(|it| it.uid),
            );
        }
        for row in &by_uid {
            if let Some(copy) = row.copied
                && there.contains(&copy.uid)
            {
                found.insert(row.id.0, copy);
            }
        }
        tracing::info!(
            folder = target.0,
            verifiees = by_uid.len(),
            presentes = by_uid
                .iter()
                .filter(|it| found.contains_key(&it.id.0))
                .count(),
            "copies désignées par COPYUID : vérifiées dans la cible"
        );
        if rows.is_empty() {
            continue;
        }
        // Le contenu cherché, message par message.
        let mut wanted: Vec<(&Move, BlobHash, u64)> = Vec::new();
        for row in &rows {
            let (Some(item), Some(size)) = (
                store.message(row.message)?,
                store.message_size(row.message)?,
            ) else {
                // Rien à chercher : ce n'est pas une absence, c'est une question qu'on ne sait
                // pas poser.
                unknown.insert(row.id.0, COPY_UNVERIFIED);
                continue;
            };
            wanted.push((row, item.blob, size));
        }
        if wanted.is_empty() {
            continue;
        }
        let searched = wanted.len();
        // Le plus petit `UIDNEXT` d'avant parmi les témoins. Une ligne sans témoin, ou dont le
        // témoin est d'une autre validité, fait chercher dans tout le dossier : la cible a été
        // renumérotée depuis, et ses UID d'avant ne bornent plus rien.
        let from = rows
            .iter()
            .map(|it| {
                it.witness
                    .filter(|witness| witness.uidvalidity == validity)
                    .map_or(1, |witness| witness.uidnext)
            })
            .min()
            .unwrap_or(1)
            .max(1);
        // Une copie de la cible ne compte que pour **une** ligne, par la taille comme par le
        // `Message-ID` : deux copies source du même message ne se purgent pas sur la foi d'un seul
        // exemplaire. Celles que le `COPYUID` désigne sont déjà prises.
        let mut taken: HashSet<u32> = by_uid
            .iter()
            .filter_map(|it| found.get(&it.id.0))
            .map(|it| it.uid)
            .collect();
        // `n:*` rend le dernier message quand `n` le dépasse (RFC 3501 §9) : un candidat de
        // trop, que la comparaison de contenu écarte.
        let candidates = client.uid_fetch(&format!("{from}:*"), "UID RFC822.SIZE FLAGS")?;
        for candidate in candidates {
            if wanted.is_empty() {
                break;
            }
            let Some(size) = candidate.size else {
                continue;
            };
            if marked_deleted(&candidate) || taken.contains(&candidate.uid) {
                continue;
            }
            let matching: Vec<usize> = wanted
                .iter()
                .enumerate()
                .filter(|(_, (_, _, want))| *want == size)
                .map(|(index, _)| index)
                .collect();
            if matching.is_empty() {
                continue;
            }
            let fetched = client.uid_fetch(&candidate.uid.to_string(), "UID BODY.PEEK[]")?;
            let Some(body) = fetched
                .into_iter()
                .find(|it| it.uid == candidate.uid)
                .and_then(|it| it.body)
            else {
                continue;
            };
            let hash = BlobHash::of(&body);
            if let Some(index) = matching.iter().copied().find(|it| wanted[*it].1 == hash) {
                let (row, _, _) = wanted.remove(index);
                taken.insert(candidate.uid);
                found.insert(
                    row.id.0,
                    CopiedAs {
                        uid: candidate.uid,
                        uidvalidity: validity,
                    },
                );
            }
        }
        let by_size = searched - wanted.len();
        // Ce que la taille n'a pas désigné, par le `Message-ID` — et les mêmes octets.
        let mut by_id = 0_usize;
        for (row, blob, _) in wanted {
            match by_message_id(client, store, row, blob, &taken)? {
                Some(uid) => {
                    taken.insert(uid);
                    found.insert(
                        row.id.0,
                        CopiedAs {
                            uid,
                            uidvalidity: validity,
                        },
                    );
                    by_id += 1;
                }
                None => {
                    unknown.insert(row.id.0, COPY_NOT_FOUND);
                }
            }
        }
        tracing::info!(
            folder = target.0,
            cherchees = searched,
            par_taille = by_size,
            par_message_id = by_id,
            "copie sans UID connu : recherche par contenu dans la cible"
        );
    }
    Ok(Located { found, unknown })
}

/// Cherche dans la cible — **sélectionnée** — une copie aux mêmes octets que le message d'une
/// ligne, par son `Message-ID`. Rend son UID, ou `None` : pas de `Message-ID` utilisable, aucun
/// candidat, aucun aux mêmes octets, ou un serveur qui refuse la recherche. Un UID de `taken` —
/// déjà la copie d'une autre ligne — n'est pas candidat.
///
/// Voir [`locate_copies`] : le `Message-ID` désigne des candidats, **les octets décident**.
fn by_message_id<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    row: &Move,
    blob: BlobHash,
    taken: &HashSet<u32>,
) -> Result<Option<u32>> {
    let Some(id) = store.rfc822_id(row.message)? else {
        return Ok(None);
    };
    // `mail-parser` rend l'identifiant sans ses chevrons, l'en-tête les porte (RFC 5322 §3.6.4) :
    // les remettre réduit les candidats à ceux qui le contiennent en entier.
    let id = id.trim().trim_start_matches('<').trim_end_matches('>');
    if id.is_empty() {
        return Ok(None);
    }
    let uids = match client.uid_search_header("Message-ID", &format!("<{id}>")) {
        Ok(Some(uids)) => uids,
        // Un identifiant qui ne tient pas dans une chaîne citée : rien n'est parti.
        Ok(None) => return Ok(None),
        // Un serveur qui ne sert pas ce critère : la recherche n'a rien dit, la ligne attend.
        Err(error) if error.is_refusal() => {
            tracing::info!(
                folder = row.folder.0,
                "recherche par Message-ID refusée par le serveur"
            );
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let uids: Vec<u32> = uids.into_iter().filter(|it| !taken.contains(it)).collect();
    let uids = &uids[uids.len().saturating_sub(MESSAGE_ID_CANDIDATES)..];
    let Some(set) = crate::sync::uid_set(uids) else {
        return Ok(None);
    };
    let mut matched = None;
    // Un corps à la fois, haché puis lâché ; `PEEK`, pour ne pas marquer lue la copie qu'on
    // vérifie.
    client.uid_fetch_each(&set, "UID FLAGS BODY.PEEK[]", &mut |fetched| {
        if matched.is_none()
            && uids.contains(&fetched.uid)
            && !marked_deleted(&fetched)
            && fetched
                .body
                .as_deref()
                .is_some_and(|body| BlobHash::of(body) == blob)
        {
            matched = Some(fetched.uid);
        }
        Ok(())
    })?;
    Ok(matched)
}

/// Ce que [`locate_copies`] a appris de la cible.
struct Located {
    /// Par numéro de ligne, la copie trouvée — aux mêmes octets, ou désignée par son UID.
    found: HashMap<i64, CopiedAs>,
    /// Les lignes dont la copie n'est ni trouvée ni dite absente, avec la phrase qui dit pourquoi.
    unknown: HashMap<i64, &'static str>,
}

/// Vrai si une réponse `FETCH` porte `\Deleted`.
fn marked_deleted(fetched: &crate::client::Fetched) -> bool {
    fetched
        .flags
        .iter()
        .flatten()
        .any(|it| it.eq_ignore_ascii_case("\\Deleted"))
}

/// Des lignes `copied` dont la copie **n'est plus dans la cible** : retire de la source le
/// `\Deleted` que la purge y avait posé, puis les rend à `pending` — l'état du serveur est de
/// nouveau celui d'avant le geste, et le passage copiera de nouveau.
///
/// **La marque d'abord.** Rendue à `pending` avec `\Deleted`, la ligne serait recopiée avec la
/// marque — `COPY` garde les drapeaux —, ou refusée et rendue à la liste source avec un message
/// que la prochaine purge de Thunderbird effacerait. Un refus de retirer la marque laisse donc
/// la ligne `copied`, la phrase rangée, et **sans purge** : la source garde le seul exemplaire.
///
/// La source doit être sélectionnée. Rend les numéros des lignes laissées `copied`.
fn release_vanished<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    source: &Discovered,
    vanished: &[Move],
    marked: &mut HashMap<u32, bool>,
    now: i64,
) -> Result<Vec<i64>> {
    let mut kept = Vec::new();
    for chunk in vanished.chunks(BATCH) {
        let ours: Vec<u32> = chunk
            .iter()
            .map(|it| it.uid)
            .filter(|uid| marked.get(uid).copied().unwrap_or(false))
            .collect();
        match client.clear_deleted(&ours) {
            Ok(()) => {
                for uid in &ours {
                    marked.insert(*uid, false);
                }
                let released = store.release_copied(chunk, COPY_VANISHED, now)?;
                tracing::warn!(
                    folder = source.folder.0,
                    lignes = released,
                    "copie disparue de la cible : la source n'est pas purgée, le déplacement \
                     repart du début"
                );
            }
            Err(error) if error.is_refusal() => {
                store.note_move_errors(
                    chunk,
                    &server_said(
                        "retirer la marque de suppression de la source, alors que la copie a \
                         disparu de la cible ; la source n'est pas purgée",
                        &error,
                    ),
                    now,
                )?;
                kept.extend(chunk.iter().map(|it| it.id.0));
                tracing::warn!(
                    folder = source.folder.0,
                    lignes = chunk.len(),
                    "copie disparue de la cible, marque de la source non retirée : rien n'est \
                     purgé"
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(kept)
}

/// Des lignes `copied` dont la copie n'est **ni trouvée ni dite absente** : elles attendent, sans
/// purge ni nouvelle copie, et l'utilisateur peut les annuler ([`Store::cancel_move`]).
///
/// ## Notre marque d'abord, comme pour [`release_vanished`]
///
/// Une ligne qui avait un UID de copie — sous une validité que la cible n'a plus, ou chez une cible
/// qui n'en annonce plus — a peut-être déjà vu sa purge poser `\Deleted` sur la source. Sa marque
/// est retirée, **sur son seul UID**, avant que la ligne ne perde l'UID de sa copie et ne devienne
/// annulable : annulée avec la marque, elle rendrait à la liste un message que la prochaine purge
/// de n'importe quel client effacerait, sans copie établie ailleurs. Un refus de la retirer laisse
/// la ligne telle quelle — UID gardé, donc pas annulable —, la phrase du serveur rangée.
///
/// Une ligne qui n'avait pas d'UID de copie n'a jamais eu notre marque : la purge ne part que sur
/// une copie désignée. Une marque sur sa source est celle d'un autre client, et n'est pas touchée.
///
/// La source doit être sélectionnée. Rend le nombre de lignes qui attendent.
fn hold_unknown<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    source: &Discovered,
    unsure: &[Move],
    reasons: &HashMap<i64, &'static str>,
    marked: &mut HashMap<u32, bool>,
    now: i64,
) -> Result<usize> {
    let mut waiting = 0;
    let mut cleared: Vec<&Move> = Vec::new();
    for chunk in unsure.chunks(BATCH) {
        let ours: Vec<u32> = chunk
            .iter()
            .filter(|it| it.copied.is_some())
            .map(|it| it.uid)
            .filter(|uid| marked.get(uid).copied().unwrap_or(false))
            .collect();
        match client.clear_deleted(&ours) {
            Ok(()) => {
                for uid in &ours {
                    marked.insert(*uid, false);
                }
                cleared.extend(chunk);
            }
            Err(error) if error.is_refusal() => {
                // La marque reste : les lignes marquées gardent leur UID, les autres attendent.
                let (stuck, free): (Vec<&Move>, Vec<&Move>) =
                    chunk.iter().partition(|it| ours.contains(&it.uid));
                let stuck: Vec<Move> = stuck.into_iter().cloned().collect();
                waiting += store.note_move_errors(
                    &stuck,
                    &server_said(
                        "retirer la marque de suppression de la source, alors que la copie n'est \
                         pas retrouvée dans la cible ; la source n'est pas purgée",
                        &error,
                    ),
                    now,
                )?;
                cleared.extend(free);
            }
            Err(error) => return Err(error),
        }
    }
    for reason in [COPY_NOT_FOUND, COPY_UNVERIFIED] {
        let rows: Vec<Move> = cleared
            .iter()
            .filter(|it| reasons.get(&it.id.0).copied().unwrap_or(COPY_NOT_FOUND) == reason)
            .map(|it| (*it).clone())
            .collect();
        waiting += store.hold_unknown_copies(&rows, reason, now)?;
    }
    tracing::warn!(
        folder = source.folder.0,
        lignes = unsure.len(),
        "copie ni retrouvée ni absente dans la cible : ni purge ni nouvelle copie"
    );
    Ok(waiting)
}

/// Relit les lignes tenues en main, dans leur état actuel. Une ligne disparue est oubliée.
fn reread(store: &Store, folder: FolderId, held: &[Move]) -> Result<Vec<Move>> {
    let ids: HashSet<i64> = held.iter().map(|it| it.id.0).collect();
    Ok(store
        .moves_in(folder, now())?
        .into_iter()
        .filter(|it| ids.contains(&it.id.0))
        .collect())
}

/// La cible de chaque ligne existe chez le serveur : la crée pour un `--create`, refuse une ligne
/// dont la cible connue n'est plus annoncée. Rend les lignes prêtes, relues, et le nombre de
/// dossiers créés.
///
/// **Seulement s'il reste quelque chose à déplacer** : l'appelant n'arrive ici qu'avec des lignes
/// dont la source a encore la copie. Un dossier n'est jamais créé pour un message déjà parti.
#[allow(clippy::too_many_arguments)]
fn ensure_targets<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    source: &Discovered,
    folders: &[Discovered],
    rows: Vec<Move>,
    created: &mut HashMap<String, FolderId>,
    report: &mut MovesReport,
) -> Result<Vec<Move>> {
    let now = now();
    let mut gone: Vec<Move> = Vec::new();
    let mut to_create: Vec<String> = Vec::new();
    for row in &rows {
        match &row.target {
            MoveTarget::Folder(id) => {
                if !folders.iter().any(|it| it.folder == *id) {
                    gone.push(row.clone());
                }
            }
            MoveTarget::Create(path) => {
                if !to_create.contains(path) {
                    to_create.push(path.clone());
                }
            }
        }
    }
    refuse_or_note(store, &gone, TARGET_GONE, now, report)?;

    let mut retargeted = false;
    for path in to_create {
        let waiting: Vec<Move> = rows
            .iter()
            .filter(|it| it.target == MoveTarget::Create(path.clone()))
            .cloned()
            .collect();
        match create_target(client, store, account, folders, &path, created)? {
            // Le chemin désigne la source elle-même : le geste le refuse sur le chemin du store,
            // ceci couvre un `LIST` qui le résoudrait autrement.
            Ok((folder, _)) if folder == source.folder => {
                refuse_or_note(store, &waiting, SAME_AS_SOURCE, now, report)?;
            }
            Ok((folder, made)) => {
                store.retarget_created(source.folder, &path, folder)?;
                retargeted = true;
                report.created += usize::from(made);
            }
            Err(reason) => refuse_or_note(store, &waiting, &reason, now, report)?,
        }
    }
    let gone_ids: HashSet<i64> = gone.iter().map(|it| it.id.0).collect();
    // Relues : la prise ne prend une ligne que telle qu'elle a été lue, et le reciblage a changé
    // la cible de celles qu'on tenait.
    let rows = if retargeted {
        reread(store, source.folder, &rows)?
    } else {
        rows
    };
    let ready = rows
        .into_iter()
        .filter(|it| !gone_ids.contains(&it.id.0))
        .filter(|it| matches!(it.target, MoveTarget::Folder(_)))
        .filter(|it| it.state != MoveState::Refused)
        .collect();
    Ok(ready)
}

/// `CREATE` d'une cible `--create`, puis son dossier dans le store. Rend le dossier et s'il a
/// été créé par ce passage — ou, à l'intérieur, la phrase du refus.
///
/// ## Trois façons d'exister déjà
///
/// Dans le `LIST` du passage ; créé par ce passage pour une autre source (`created`) ; créé par un
/// autre client entre le `LIST` et le `CREATE`. La troisième ne se voit qu'à la réponse, et un
/// serveur sans `[ALREADYEXISTS]` (RFC 5530) la dit par un `NO` nu : **on ne devine pas, on
/// demande** — un `LIST` qui annonce le nom vaut existence, quoi qu'ait dit le refus.
///
/// ## Le nom rangé est celui que la découverte donnera
///
/// `folders.path` est la forme affichée du nom de serveur ([`crate::sync::display_path_of`]). Un
/// dossier rangé sous le chemin tapé et découvert ensuite sous un autre ferait deux dossiers dans
/// le store, dont un fantôme. D'où le refus d'un niveau qui contient le séparateur du serveur :
/// « Projet v1.2 » sur un serveur à `.` créerait `Projet v1` et son enfant `2`.
fn create_target<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    folders: &[Discovered],
    path: &str,
    created: &mut HashMap<String, FolderId>,
) -> Result<std::result::Result<(FolderId, bool), String>> {
    if let Some(folder) = created.get(path) {
        return Ok(Ok((*folder, false)));
    }
    // Déjà là — créée par un autre client, ou par un passage coupé après le `CREATE`.
    if let Some(listed) = folders.iter().find(|it| it.path == path) {
        return Ok(Ok((listed.folder, false)));
    }
    // Le séparateur que le `LIST` du passage annonce : `folders.path` est en `/`, le serveur a
    // le sien. Une hiérarchie plate garde le `/` comme un caractère du nom.
    let delimiter = folders.iter().find_map(|it| it.delimiter);
    if let Some(delimiter) = delimiter.filter(|it| *it != b'/')
        && path
            .split('/')
            .any(|segment| segment.contains(char::from(delimiter)))
    {
        return Ok(Err(delimiter_in_name(delimiter)));
    }
    let remote = remote_name_for(path, delimiter);
    match client.create(&remote) {
        Ok(()) => {}
        // Créée entre le `LIST` et ici, ou par un passage coupé après la réponse.
        Err(error) if error.has_code("ALREADYEXISTS") => {}
        Err(error) if error.is_refusal() => {
            if !client.list()?.iter().any(|it| it.name == remote) {
                tracing::warn!(account = account.0, "création du dossier cible refusée");
                return Ok(Err(server_said("créer le dossier cible", &error)));
            }
        }
        Err(error) => return Err(error),
    }
    let stored = crate::sync::display_path_of(&remote, delimiter);
    let kind = mailcore::FolderKind::guess(&stored);
    let writer = store.writer()?;
    let folder = writer.upsert_folder(account, &stored, kind)?;
    writer.set_remote_name(folder, &remote)?;
    writer.commit()?;
    created.insert(path.to_owned(), folder);
    // Le numéro, pas le nom : il a été tapé par l'utilisateur.
    tracing::info!(account = account.0, folder = folder.0, "dossier cible créé");
    Ok(Ok((folder, true)))
}

/// La phrase d'un nom à créer qui contient le séparateur de hiérarchie du serveur.
fn delimiter_in_name(delimiter: u8) -> String {
    let delimiter = char::from(delimiter);
    format!(
        "le nom contient « {delimiter} », le séparateur de dossiers de ce serveur : il serait créé \
         sur deux niveaux, sous un autre nom que celui demandé. Choisissez un nom sans \
         « {delimiter} » — « / » sépare les sous-dossiers. Rien n'a été touché."
    )
}

/// Le nom à envoyer pour un chemin du store : chaque segment encodé en UTF-7 modifié, joints par
/// le séparateur du serveur.
fn remote_name_for(path: &str, delimiter: Option<u8>) -> Vec<u8> {
    match delimiter {
        Some(delimiter) if delimiter != b'/' => {
            let mut out = Vec::with_capacity(path.len());
            for (index, segment) in path.split('/').enumerate() {
                if index > 0 {
                    out.push(delimiter);
                }
                out.extend_from_slice(&crate::mutf7::encode(segment));
            }
            out
        }
        _ => crate::mutf7::encode(path),
    }
}

/// Les lignes regroupées par cible, dans l'ordre de leur numéro.
fn group_by_target(rows: Vec<Move>) -> Vec<(FolderId, Vec<Move>)> {
    let mut out: Vec<(FolderId, Vec<Move>)> = Vec::new();
    for row in rows {
        let MoveTarget::Folder(target) = row.target else {
            continue;
        };
        match out.iter_mut().find(|(id, _)| *id == target) {
            Some((_, group)) => group.push(row),
            None => out.push((target, vec![row])),
        }
    }
    out
}

/// Le nom de serveur d'une cible, depuis le `LIST` du passage ou le store.
fn target_name(store: &Store, target: FolderId) -> Result<Vec<u8>> {
    Ok(store.sync_state(target)?.remote_name)
}

/// `UID MOVE` d'un lot : prise en `moving`, validée, **puis** la commande.
fn transfer_by_move<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    source: &Discovered,
    target: &FolderId,
    rows: &[Move],
    now: i64,
) -> Result<MovesReport> {
    let mut report = MovesReport::default();
    let name = target_name(store, *target)?;
    if name.is_empty() {
        refuse_or_note(store, rows, TARGET_GONE, now, &mut report)?;
        return Ok(report);
    }
    let claimed = store.claim_moves(rows, MoveState::Moving, None, now)?;
    if claimed.is_empty() {
        return Ok(report);
    }
    let uids: Vec<u32> = claimed.iter().map(|it| it.uid).collect();
    match client.uid_move(&uids, &name) {
        // **Un `OK` ne vaut pas une source vide** : la présence se redemande, comme après un
        // `NO`. Un UID encore là reste `moving`, la phrase rangée, et le passage suivant le
        // trouvera présent, donc pas déplacé — `MOVE` est atomique par message.
        Ok(copyuid) => {
            let copied = copied_map(copyuid.as_ref());
            let present = present_copies(client, &claimed)?;
            let (kept, gone): (Vec<Move>, Vec<Move>) =
                claimed.into_iter().partition(|it| present.has(it.uid));
            report.finished += store.finish_moves(source.folder, &gone, &copied)?;
            if !kept.is_empty() {
                report.waiting += store.note_move_errors(&kept, MOVE_SAID_OK, now)?;
                tracing::warn!(
                    folder = source.folder.0,
                    lignes = kept.len(),
                    "UID MOVE répondu OK, la source a encore ces copies"
                );
            }
        }
        // **`MOVE` est atomique par message, pas par lot** (RFC 6851 §3.3) : un `NO` peut suivre
        // un déplacement partiel, voire complet. La présence se redemande — la source est encore
        // sélectionnée : un UID parti est fait, seuls les présents n'ont rien laissé et sont
        // `refused`. Les lire tous comme refusés rendrait à la liste source un message qu'elle n'a
        // plus.
        Err(error) if error.is_refusal() => {
            let reason = refusal_reason(&error);
            let present = present_copies(client, &claimed)?;
            let (kept, gone): (Vec<Move>, Vec<Move>) =
                claimed.into_iter().partition(|it| present.has(it.uid));
            report.finished += store.finish_moves(source.folder, &gone, &HashMap::new())?;
            report.refused += store.refuse_moves(&kept, &reason, now)?;
            tracing::warn!(
                folder = source.folder.0,
                refuses = kept.len(),
                partis = gone.len(),
                "UID MOVE refusé"
            );
        }
        Err(error) => return Err(error),
    }
    Ok(report)
}

/// `UID COPY` d'un lot : témoin, prise en `copying`, validée, **puis** la commande ; `copied`
/// ensuite, validé. Rend les lignes que la purge peut prendre **dans ce passage** : celles que le
/// `COPYUID` cite.
///
/// ## Le `COPYUID` dit ce qui a été copié, l'`OK` non
///
/// Un UID que le `COPYUID` ne cite pas n'a pas de copie connue : il reste `copying`, et le
/// passage suivant la cherche par contenu avant d'en refaire une. Le purger effaçait un message
/// qui n'était nulle part ailleurs. Sans `COPYUID` du tout, les lignes passent à `copied` — le
/// serveur a dit `OK` —, mais leur purge attend le passage suivant, qui cherche la copie dans la
/// cible avant de purger. Ne la trouvant pas, il **ne recopie pas** : la ligne attend, annulable
/// ([`hold_unknown`]).
fn transfer_by_copy<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    target: &FolderId,
    rows: &[Move],
    now: i64,
) -> Result<(MovesReport, Vec<Move>)> {
    let mut report = MovesReport::default();
    let name = target_name(store, *target)?;
    if name.is_empty() {
        refuse_or_note(store, rows, TARGET_GONE, now, &mut report)?;
        return Ok((report, Vec::new()));
    }
    // **Le témoin d'abord** : ce que la cible annonçait avant la copie. C'est lui qui borne la
    // recherche d'une copie dont la réponse se perdrait.
    let status = match client.status(&name, "UIDNEXT UIDVALIDITY") {
        Ok(status) => status,
        Err(error) if error.is_refusal() => {
            refuse_or_note(store, rows, &refusal_reason(&error), now, &mut report)?;
            return Ok((report, Vec::new()));
        }
        Err(error) => return Err(error),
    };
    let witness = match (status.uidvalidity, status.uidnext) {
        (Some(uidvalidity), Some(uidnext)) => Some(Witness {
            uidvalidity,
            uidnext,
        }),
        // Sans témoin, la reprise cherchera dans tout le dossier : plus cher, pas faux.
        _ => None,
    };
    let claimed = store.claim_moves(rows, MoveState::Copying, witness, now)?;
    if claimed.is_empty() {
        return Ok((report, Vec::new()));
    }
    let uids: Vec<u32> = claimed.iter().map(|it| it.uid).collect();
    match client.uid_copy(&uids, &name) {
        Ok(None) => {
            let marks: Vec<(mailcore::store::moves::MoveId, Option<CopiedAs>)> =
                claimed.iter().map(|it| (it.id, None)).collect();
            report.waiting += store.mark_copied(&marks, now)?;
            tracing::info!(
                lignes = claimed.len(),
                "copie sans COPYUID : la purge attend la vérification du passage suivant"
            );
            Ok((report, Vec::new()))
        }
        Ok(Some(copyuid)) => {
            let copied = copied_map(Some(&copyuid));
            let (said, unsaid): (Vec<Move>, Vec<Move>) = claimed
                .into_iter()
                .partition(|it| copied.contains_key(&it.uid));
            let marks: Vec<(mailcore::store::moves::MoveId, Option<CopiedAs>)> = said
                .iter()
                .map(|it| (it.id, copied.get(&it.uid).copied()))
                .collect();
            store.mark_copied(&marks, now)?;
            if !unsaid.is_empty() {
                report.waiting += store.note_move_errors(&unsaid, COPY_UNSAID, now)?;
                tracing::warn!(
                    lignes = unsaid.len(),
                    "UID COPY répondu OK, COPYUID muet sur ces copies : pas de purge"
                );
            }
            let copied_rows = said
                .into_iter()
                .map(|mut it| {
                    it.copied = copied.get(&it.uid).copied();
                    it.state = MoveState::Copied;
                    it
                })
                .collect();
            Ok((report, copied_rows))
        }
        // Un `COPY` refusé a rendu la cible dans son état d'avant (RFC 3501 §6.4.7).
        Err(error) if error.is_refusal() => {
            let reason = refusal_reason(&error);
            report.refused += store.refuse_moves(&claimed, &reason, now)?;
            Ok((report, Vec::new()))
        }
        Err(error) => Err(error),
    }
}

/// `\Deleted` puis `UID EXPUNGE`, sur **nos** UID seulement, puis le store.
fn purge<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    source: &Discovered,
    rows: &[Move],
    can: Can,
    now: i64,
) -> Result<MovesReport> {
    let mut report = MovesReport::default();
    // **Seule une copie désignée ouvre la purge.** Une ligne sans UID de copie s'annule sans rien
    // demander au serveur, parce qu'elle ne porte jamais notre `\Deleted` : c'est ici que ça se
    // tient. Le passage ne devrait jamais en amener une — une copie retrouvée est confirmée avant
    // —, et une qui arriverait attend.
    let (rows, unnamed): (Vec<Move>, Vec<Move>) =
        rows.iter().cloned().partition(|it| it.copied.is_some());
    if !unnamed.is_empty() {
        report.waiting += unnamed.len();
        tracing::warn!(
            folder = source.folder.0,
            lignes = unnamed.len(),
            "purge demandée sans copie désignée : refusée"
        );
    }
    let rows = rows.as_slice();
    if rows.is_empty() {
        return Ok(report);
    }
    if !can.uidplus {
        // Une ligne copiée ne retombe jamais au `COPY`, et la seule autre purge est celle de toute
        // la boîte : elle attend que le serveur annonce de nouveau `UIDPLUS`.
        store.note_move_errors(rows, NO_EXTENSION, now)?;
        report.waiting += rows.len();
        return Ok(report);
    }
    for chunk in rows.chunks(BATCH) {
        let uids: Vec<u32> = chunk.iter().map(|it| it.uid).collect();
        let done = client
            .store_deleted(&uids)
            .and_then(|()| client.uid_expunge(&uids));
        match done {
            // **Un `OK` ne vaut pas une source vide**, comme pour `MOVE` : un UID encore là reste
            // `copied`, la phrase rangée, et le passage suivant revérifie la copie puis purge.
            Ok(()) => {
                let present = present_copies(client, chunk)?;
                let (kept, gone): (Vec<Move>, Vec<Move>) =
                    chunk.iter().cloned().partition(|it| present.has(it.uid));
                let copied: HashMap<u32, CopiedAs> = gone
                    .iter()
                    .filter_map(|it| it.copied.map(|copy| (it.uid, copy)))
                    .collect();
                report.finished += store.finish_moves(source.folder, &gone, &copied)?;
                if !kept.is_empty() {
                    report.waiting += store.note_move_errors(&kept, PURGE_SAID_OK, now)?;
                    tracing::warn!(
                        folder = source.folder.0,
                        lignes = kept.len(),
                        "UID EXPUNGE répondu OK, la source a encore ces copies"
                    );
                }
            }
            // **Après la copie, un refus n'est jamais `refused`** : la ligne reste `copied`, et
            // chaque passage reprend à la vérification de la copie, puis à la purge.
            Err(error) if error.is_refusal() => {
                // La phrase dit ce qui a été refusé : la copie est faite, c'est la purge qui ne
                // l'est pas. « Déplacer » faisait croire que rien n'était parti.
                report.waiting += store.note_move_errors(
                    chunk,
                    &server_said(
                        "retirer le message du dossier source (la copie est faite dans la cible)",
                        &error,
                    ),
                    now,
                )?;
                tracing::warn!(
                    folder = source.folder.0,
                    lignes = chunk.len(),
                    "purge refusée : les copies sont faites, la source attend"
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(report)
}

/// Refuse les lignes `pending` et range la phrase sur les autres, qui gardent leur état. Les
/// unes comptent en refus, les autres en attente.
fn refuse_or_note(
    store: &Store,
    rows: &[Move],
    reason: &str,
    now: i64,
    report: &mut MovesReport,
) -> Result<()> {
    let (pending, taken): (Vec<Move>, Vec<Move>) = rows
        .iter()
        .cloned()
        .partition(|it| it.state == MoveState::Pending);
    report.refused += store.refuse_moves(&pending, reason, now)?;
    report.waiting += store.note_move_errors(&taken, reason, now)?;
    Ok(())
}

/// La phrase d'un refus de transfert. `[TRYCREATE]` dit que la cible n'existe pas : on nomme le
/// geste qui la créerait.
fn refusal_reason(error: &Error) -> String {
    if error.has_code("TRYCREATE") {
        return NO_TARGET.to_owned();
    }
    server_said("déplacer", error)
}

/// La phrase d'un refus, avec ce que le serveur a dit.
fn server_said(what: &str, error: &Error) -> String {
    match error {
        Error::Refused { reason, .. } => {
            format!("le serveur a refusé de {what} : {}", reason.trim())
        }
        other => format!("{what} : {other}"),
    }
}

/// `COPYUID` en table, par UID source.
fn copied_map(copyuid: Option<&crate::client::CopyUid>) -> HashMap<u32, CopiedAs> {
    copyuid
        .map(|it| {
            it.pairs
                .iter()
                .map(|(from, to)| {
                    (
                        *from,
                        CopiedAs {
                            uid: *to,
                            uidvalidity: it.uidvalidity,
                        },
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |it| i64::try_from(it.as_secs()).unwrap_or(0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod purge_guard {
    use mailcore::store::moves::MoveId;
    use mailcore::{FolderId, MessageId};
    use mailfake::{Config, Server};

    use super::*;

    /// Une ligne `copied` sans copie désignée ne porte jamais notre `\Deleted` : c'est ce qui rend
    /// son annulation sûre sans parler au serveur. La poussée ne devrait jamais en amener une à la
    /// purge — une copie retrouvée est confirmée avant —, et `purge` la refuse quand même, sans
    /// une commande.
    #[test]
    fn a_row_without_a_known_copy_is_never_marked_nor_expunged() {
        let server = Server::start(Config::with_inbox()).unwrap();
        let stream = std::net::TcpStream::connect(server.address()).unwrap();
        let mut client = Client::greet(stream).unwrap();
        client.login("marie@exemple.fr", "secret").unwrap();
        client.select(b"INBOX").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(camino::Utf8Path::from_path(dir.path()).unwrap()).unwrap();
        let source = Discovered {
            folder: FolderId(1),
            remote_name: b"INBOX".to_vec(),
            path: "INBOX".to_owned(),
            kind: mailcore::FolderKind::Inbox,
            delimiter: Some(b'/'),
            attributes: Vec::new(),
        };
        let row = Move {
            id: MoveId(1),
            folder: FolderId(1),
            uid: 2,
            uidvalidity: 1_000,
            message: MessageId(1),
            target: MoveTarget::Folder(FolderId(2)),
            state: MoveState::Copied,
            asked_at: 1,
            tried_at: None,
            last_error: None,
            witness: None,
            copied: None,
            filter: None,
        };
        let can = Can {
            move_ext: false,
            uidplus: true,
            gmail: false,
        };

        let report = purge(&mut client, &store, &source, &[row], can, 2).unwrap();

        assert_eq!(report.waiting, 1);
        let written: Vec<String> = server
            .commands()
            .into_iter()
            .filter(|it| it.starts_with("UID STORE") || it.starts_with("UID EXPUNGE"))
            .collect();
        assert!(written.is_empty(), "{written:?}");
        assert!(
            server.mailbox("INBOX").unwrap().messages[1]
                .flags
                .is_empty()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::remote_name_for;

    #[test]
    fn a_created_path_takes_the_server_delimiter_and_is_encoded_per_segment() {
        assert_eq!(
            remote_name_for("Archives/été", Some(b'.')),
            b"Archives.&AOk-t&AOk-"
        );
        assert_eq!(
            remote_name_for("Archives/été", Some(b'/')),
            b"Archives/&AOk-t&AOk-"
        );
        assert_eq!(remote_name_for("A&B", None), b"A&-B");
    }
}
