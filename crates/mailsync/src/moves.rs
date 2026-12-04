//! La poussée des déplacements : ce que `Store::request_moves` a mis en file, dit au serveur.
//!
//! La conception est `docs/design-deplacement.md` ; ce module en est l'algorithme, par dossier
//! source. Trois règles le tiennent, et chacune a son test dans `tests/deplacement.rs` :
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
//!   question**.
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

use mailcore::store::moves::{CopiedAs, Move, MoveState, MoveTarget, Witness};
use mailcore::{AccountId, BlobHash, FolderId, Store};

use crate::client::Client;
use crate::error::{Error, Result};
use crate::sync::Discovered;

/// Le plus de lignes par commande. La moisson en prend autant : un ensemble d'UID se compresse
/// en plages, mais un dossier de dix mille messages éparpillés ferait une ligne de commande que
/// certains serveurs refusent.
const BATCH: usize = 100;

/// Ni `MOVE` ni `UIDPLUS` : la seule façon de retirer de la source serait une purge de boîte.
pub const NO_EXTENSION: &str = "le serveur n'annonce ni MOVE ni UIDPLUS : déplacer demanderait une \
     purge qui emporterait aussi les messages qu'un autre client a marqués supprimés. Rien n'a été \
     touché.";

/// La cible n'existe pas chez le serveur, et le geste n'a pas demandé de la créer.
pub const NO_TARGET: &str =
    "le dossier n'existe pas sur le serveur ; relancez avec --create. Rien n'a été touché.";

/// La cible connue du store n'est plus dans le `LIST` du passage.
pub const TARGET_GONE: &str = "le dossier cible n'est plus annoncé par le serveur ; choisissez-en \
     un autre, ou relancez avec --create. Rien n'a été touché.";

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

/// Ce qu'un passage a fait pour un dossier source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovesReport {
    /// Lignes terminées : la source n'a plus la copie.
    pub finished: usize,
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
        if store.has_moves(folder.folder)? {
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
    for source in sources {
        crate::sync::push_seen(client, store, source.folder, &source.remote_name)?;
        match push_folder(client, store, account, source, folders) {
            Ok(one) => report.add(&one),
            // Un refus qui remonte jusqu'ici est celui d'une **lecture** — la présence, l'`EXAMINE`
            // d'une cible pendant une reprise : chaque commande d'écriture range le sien. Il n'a
            // rien décidé ; les lignes attendent dans leur état, et la moisson continue. Le laisser
            // remonter arrêterait la synchronisation de tout le compte, à chaque passage, pour une
            // ligne `copying` que rien ne peut annuler.
            Err(error) if error.is_refusal() => {
                let rows = store.moves_in(source.folder)?;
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
) -> Result<MovesReport> {
    let mut report = MovesReport::default();
    let can = Can {
        move_ext: client.has("MOVE"),
        uidplus: client.has("UIDPLUS"),
        gmail: client.has("X-GM-EXT-1"),
    };
    let now = now();
    // Relues **sous le verrou** : le lot d'avant le verrou est une lecture ancienne.
    let rows = store.moves_in(source.folder)?;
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
    // autre client. La source ne l'a plus ; la ligne se termine sans commande. ---
    let present = present_uids(client, &live)?;
    let (live, gone): (Vec<Move>, Vec<Move>) =
        live.into_iter().partition(|it| present.contains(&it.uid));
    report.finished += store.finish_moves(source.folder, &gone, &HashMap::new())?;
    if !gone.is_empty() {
        tracing::info!(
            folder = source.folder.0,
            lignes = gone.len(),
            "déplacements déjà faits : la source n'a plus ces copies"
        );
    }

    // --- la reprise d'un `copying` : la copie a-t-elle eu lieu ? On demande avant de refaire ---
    let recovering: Vec<&Move> = live
        .iter()
        .filter(|it| it.state == MoveState::Copying)
        .collect();
    if !recovering.is_empty() {
        let found = find_lost_copies(client, store, &recovering, folders)?;
        let marked: Vec<(mailcore::store::moves::MoveId, Option<CopiedAs>)> =
            found.iter().map(|(id, copy)| (*id, Some(*copy))).collect();
        store.mark_copied(&marked, now)?;
        // La recherche a ouvert les cibles : la source se rouvre, et sa validité se relit — elle
        // a pu changer pendant ce temps, et rien ne part sous une autre.
        let Some(again) = select_source(client, store, source, &live, now, &mut report)? else {
            return Ok(report);
        };
        if again != validity {
            report.waiting += live.len();
            return Ok(report);
        }
    }
    // Relues : la reprise a pu passer des lignes à `copied`, et la prise ne prend une ligne que
    // telle qu'elle a été lue.
    let live = reread(store, source.folder, &live)?;

    // --- 4 et 5. la cible, puis le transfert ---
    let (to_purge, to_transfer): (Vec<Move>, Vec<Move>) = live
        .into_iter()
        .partition(|it| it.state == MoveState::Copied);
    let mut to_purge = to_purge;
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
    if can.gmail {
        // **Les attributs du `LIST` du passage**, pas `folders.kind` : un rôle deviné sur un nom
        // ne vaut pas une déclaration du serveur, et `\Flagged` ou `\Important` n'ont pas de
        // rôle dans le store.
        let target = match &row.target {
            MoveTarget::Folder(id) => folders.iter().find(|it| it.folder == *id),
            MoveTarget::Create(_) => None,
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

/// Les UID que la source a encore, parmi ceux des lignes. `UID FETCH (UID)` ne rend que ceux qui
/// existent, et ne dépend pas de la façon dont un serveur répond à un `MOVE` sur un absent.
fn present_uids<S: Read + Write>(client: &mut Client<S>, rows: &[Move]) -> Result<HashSet<u32>> {
    let mut present = HashSet::new();
    let uids: Vec<u32> = rows.iter().map(|it| it.uid).collect();
    for chunk in uids.chunks(BATCH) {
        let Some(set) = crate::sync::uid_set(chunk) else {
            continue;
        };
        for fetched in client.uid_fetch(&set, "UID")? {
            present.insert(fetched.uid);
        }
    }
    // Un serveur peut rendre plus que demandé (`n:*`, RFC 3501 §9) : on ne garde que les nôtres.
    present.retain(|uid| uids.contains(uid));
    Ok(present)
}

/// Cherche dans la cible la copie d'une ligne `copying` dont la réponse s'est perdue.
///
/// **Par contenu** : sous la validité du témoin, les seuls UID à partir de l'`UIDNEXT` d'avant la
/// copie ; sous une autre, tout le dossier. Les tailles d'abord (`RFC822.SIZE`), puis
/// `BODY.PEEK[]` des seules tailles égales — `PEEK`, pour ne pas marquer lue la copie qu'on
/// vérifie —, hachées et comparées au contenu du message. La copie trouvée n'a pas à être **la
/// nôtre** : la propriété est « au moins une copie dans la cible », et une copie identique déjà là
/// la satisfait. C'est l'adressage par contenu appliqué à la reprise.
///
/// Rend les lignes dont une copie a été trouvée.
fn find_lost_copies<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    rows: &[&Move],
    folders: &[Discovered],
) -> Result<Vec<(mailcore::store::moves::MoveId, CopiedAs)>> {
    let mut found = Vec::new();
    let mut by_target: HashMap<FolderId, Vec<&Move>> = HashMap::new();
    for row in rows {
        if let MoveTarget::Folder(target) = row.target {
            by_target.entry(target).or_default().push(row);
        }
    }
    for (target, rows) in by_target {
        let Some(listed) = folders.iter().find(|it| it.folder == target) else {
            // La cible a disparu : la copie, s'il y en a eu une, est partie avec. La ligne
            // reste `copying`, et le transfert la refusera faute de cible.
            continue;
        };
        let examined = client.examine(&listed.remote_name)?;
        let Some(validity) = examined.uidvalidity else {
            continue;
        };
        // Le contenu cherché, message par message.
        let mut wanted: Vec<(&Move, BlobHash, u64)> = Vec::new();
        for row in &rows {
            let (Some(item), Some(size)) = (
                store.message(row.message)?,
                store.message_size(row.message)?,
            ) else {
                continue;
            };
            wanted.push((row, item.blob, size));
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
        // `n:*` rend le dernier message quand `n` le dépasse (RFC 3501 §9) : un candidat de
        // trop, que la comparaison de contenu écarte.
        let candidates = client.uid_fetch(&format!("{from}:*"), "UID RFC822.SIZE")?;
        for candidate in candidates {
            if wanted.is_empty() {
                break;
            }
            let Some(size) = candidate.size else {
                continue;
            };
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
                found.push((
                    row.id,
                    CopiedAs {
                        uid: candidate.uid,
                        uidvalidity: validity,
                    },
                ));
            }
        }
        tracing::info!(
            folder = target.0,
            cherchees = searched,
            trouvees = searched - wanted.len(),
            "reprise d'une copie sans réponse : recherche par contenu dans la cible"
        );
    }
    Ok(found)
}

/// Relit les lignes tenues en main, dans leur état actuel. Une ligne disparue est oubliée.
fn reread(store: &Store, folder: FolderId, held: &[Move]) -> Result<Vec<Move>> {
    let ids: HashSet<i64> = held.iter().map(|it| it.id.0).collect();
    Ok(store
        .moves_in(folder)?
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
fn ensure_targets<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    source: &Discovered,
    folders: &[Discovered],
    rows: Vec<Move>,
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
        match create_target(client, store, account, folders, &path)? {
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
fn create_target<S: Read + Write>(
    client: &mut Client<S>,
    store: &Store,
    account: AccountId,
    folders: &[Discovered],
    path: &str,
) -> Result<std::result::Result<(FolderId, bool), String>> {
    // Déjà là — créée par un autre client, ou par un passage coupé après le `CREATE`.
    if let Some(listed) = folders.iter().find(|it| it.path == path) {
        return Ok(Ok((listed.folder, false)));
    }
    // Le séparateur que le `LIST` du passage annonce : `folders.path` est en `/`, le serveur a
    // le sien. Une hiérarchie plate garde le `/` comme un caractère du nom.
    let delimiter = folders.iter().find_map(|it| it.delimiter);
    let remote = remote_name_for(path, delimiter);
    match client.create(&remote) {
        Ok(()) => {}
        // Créée entre le `LIST` et ici, ou par un passage coupé après la réponse.
        Err(error) if error.has_code("ALREADYEXISTS") => {}
        Err(error) if error.is_refusal() => {
            // Un `NO` sans code : peut-être « existe déjà » chez un serveur qui ne le dit pas.
            // On ne le devine pas : la phrase du serveur va sur les lignes.
            tracing::warn!(account = account.0, "création du dossier cible refusée");
            return Ok(Err(server_said("créer le dossier cible", &error)));
        }
        Err(error) => return Err(error),
    }
    let kind = mailcore::FolderKind::guess(path);
    let writer = store.writer()?;
    let folder = writer.upsert_folder(account, path, kind)?;
    writer.set_remote_name(folder, &remote)?;
    writer.commit()?;
    // Le numéro, pas le nom : il a été tapé par l'utilisateur.
    tracing::info!(account = account.0, folder = folder.0, "dossier cible créé");
    Ok(Ok((folder, true)))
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
        Ok(copyuid) => {
            let copied = copied_map(copyuid.as_ref());
            report.finished += store.finish_moves(source.folder, &claimed, &copied)?;
        }
        // **`MOVE` est atomique par message, pas par lot** (RFC 6851 §3.3) : un `NO` peut suivre
        // un déplacement partiel, voire complet. La présence se redemande — la source est encore
        // sélectionnée : un UID parti est fait, seuls les présents n'ont rien laissé et sont
        // `refused`. Les lire tous comme refusés rendrait à la liste source un message qu'elle n'a
        // plus.
        Err(error) if error.is_refusal() => {
            let reason = refusal_reason(&error);
            let present = present_uids(client, &claimed)?;
            let (kept, gone): (Vec<Move>, Vec<Move>) = claimed
                .into_iter()
                .partition(|it| present.contains(&it.uid));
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
/// ensuite, validé. Rend les lignes copiées, que la purge prend.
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
        Ok(copyuid) => {
            let copied = copied_map(copyuid.as_ref());
            let marks: Vec<(mailcore::store::moves::MoveId, Option<CopiedAs>)> = claimed
                .iter()
                .map(|it| (it.id, copied.get(&it.uid).copied()))
                .collect();
            store.mark_copied(&marks, now)?;
            let copied_rows = claimed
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
            Ok(()) => {
                let copied: HashMap<u32, CopiedAs> = chunk
                    .iter()
                    .filter_map(|it| it.copied.map(|copy| (it.uid, copy)))
                    .collect();
                report.finished += store.finish_moves(source.folder, chunk, &copied)?;
            }
            // **Après la copie, un refus n'est jamais `refused`** : la ligne reste `copied`, et
            // chaque passage reprend à la purge — jamais au `COPY`.
            Err(error) if error.is_refusal() => {
                store.note_move_errors(chunk, &refusal_reason(&error), now)?;
                report.waiting += chunk.len();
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
