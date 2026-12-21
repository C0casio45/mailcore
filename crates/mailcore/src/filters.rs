//! La passe des filtres : examiner ce qui arrive dans une boîte de réception, et demander un
//! déplacement quand une règle correspond.
//!
//! Le stockage est dans [`crate::store::filters`], le déplacement dans
//! [`crate::store::moves`] — la poussée chez le serveur est celle de tout déplacement, faite par
//! la synchronisation. La conception est dans `docs/design-filtres.md`.
//!
//! ## Le journal ne porte que des nombres
//!
//! Les valeurs d'une condition sont des adresses et des noms, un dossier cible a le nom que
//! l'utilisateur lui a donné, et une phrase de refus peut nommer une boîte : rien de tout ça ne
//! va dans `tracing` (`docs/PRIVACY.md` §8). Un test capture le journal pour le vérifier.

use std::collections::BTreeMap;
use std::io::Read;

use crate::error::{Error, Result};
use crate::model::{AccountId, MessageId};
use crate::store::Store;
use crate::store::filters::{
    Candidate, Field, Filter, FilterId, FilterOutcome, FilterSpec, Operator,
};
use crate::store::moves::{Destination, MoveRequest};

/// Les candidats lus d'un coup : assez pour ne pas multiplier les requêtes, assez peu pour qu'une
/// boîte renumérotée ne charge pas des milliers de lignes.
const BATCH: usize = 256;

/// Ce qu'on lit d'un blob pour ses destinataires : les en-têtes, jamais au-delà. Un message dont
/// les en-têtes dépassent est examiné sur ce qui a été lu.
pub const HEADER_LIMIT: usize = 64 * 1024;

/// Le bilan d'une passe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterStats {
    /// Les boîtes de réception vues pour la première fois : leur repère posé, rien déplacé.
    pub started: u64,
    /// Les messages examinés.
    pub examined: u64,
    /// Les déplacements mis en file.
    pub staged: u64,
    /// Les messages qu'un filtre voulait déplacer et que la mise en file a refusés.
    pub refused: u64,
    /// Les arrivées prises par un filtre « une fois lu » et pas encore lues : elles attendent.
    pub waiting: u64,
    /// Les attentes closes : rangées à la lecture, ou abandonnées parce que douteuses.
    pub settled: u64,
    /// Les comptes où quelque chose a été mis en file : leur synchronisation doit repasser pour
    /// pousser.
    pub accounts: Vec<AccountId>,
}

/// Le bilan d'une application à la main.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    /// Les messages de la boîte de réception qui correspondent.
    pub matched: u64,
    /// Ceux qui sont mis en file — ou le seraient, à blanc.
    pub staged: u64,
    /// Ceux qui sont refusés, avec la phrase.
    pub refused: Vec<(MessageId, String)>,
    /// Pour un filtre « une fois lu » : ceux qui ne sont pas encore lus, et qui attendent — ou
    /// attendraient, à blanc — de l'être pour partir.
    pub waiting: u64,
}

/// Les destinataires d'un message, déjà repliés : `(adresse, nom)`.
type Recipients = Vec<(String, String)>;

/// Un message qui correspond, et s'il est lu.
type Matched = (MessageId, bool);

/// Examine ce qui est arrivé dans les boîtes de réception d'un compte, ou de tous, et met en file
/// les déplacements que les filtres demandent.
///
/// Une boîte jamais vue reçoit son repère et rien d'autre. Une passe est **bornée** par le plus
/// grand UID présent à son début, et avance par UID : elle finit même si le marquage ne faisait
/// plus son travail.
///
/// # Errors
///
/// [`Error::Sqlite`] et les erreurs du store. Un blob illisible ou des en-têtes malformés ne sont
/// pas des erreurs : leurs conditions sur les destinataires ne correspondent pas.
pub fn update(store: &Store, account: Option<AccountId>, now: i64) -> Result<FilterStats> {
    let mut stats = FilterStats::default();
    for inbox in store.inboxes_to_filter(account)? {
        let Some(validity) = inbox.validity else {
            continue;
        };
        // **Une boîte jamais moissonnée jusqu'au bout est laissée pour plus tard.** Une première
        // moisson coupée — une coupure de Gmail, un job annulé, qui rend la main sans erreur —
        // laisse le début de l'historique dans le store, par UID croissant. Y poser le repère
        // ferait du reste de l'historique, moissonné ensuite au-dessus de lui, des « arrivées » :
        // un filtre rangerait des années de courrier que personne n'a demandé à ranger.
        if !inbox.synced {
            continue;
        }
        if inbox.mark.is_none() {
            store.start_filter_mark(inbox.folder)?;
            stats.started += 1;
            continue;
        }
        // **Ce qui a été lu depuis la dernière passe**, avant les arrivées : une passe sans
        // arrivée doit quand même ranger un message qu'on vient de lire.
        settle_waits(store, inbox.folder, inbox.account, now, &mut stats)?;
        // Une boîte renumérotée : tout redevient candidat, et le drapeau écarte ce qui avait été
        // examiné. Seules les vraies arrivées passent.
        let after = if inbox.mark_validity == Some(validity) {
            inbox.mark.unwrap_or(0)
        } else {
            0
        };
        let Some(upto) = store.highest_uid(inbox.folder)? else {
            continue;
        };
        if upto <= after {
            // Le cas de chaque passe sans arrivée : une requête sur la clé, et rien d'autre.
            continue;
        }

        let filters: Vec<Filter> = store
            .filters(Some(inbox.account))?
            .into_iter()
            .filter(|it| it.enabled && it.target.is_some())
            .collect();
        let needs_recipients = filters
            .iter()
            .any(|it| it.conditions.iter().any(|c| c.field == Field::Recipients));

        let mut examined: Vec<MessageId> = Vec::new();
        let mut wanted: BTreeMap<FilterId, Vec<MessageId>> = BTreeMap::new();
        let mut waits: Vec<(MessageId, FilterId)> = Vec::new();
        let mut cursor = after;
        loop {
            let batch = store.filter_candidates(inbox.folder, cursor, upto, BATCH, true)?;
            let Some(last) = batch.last() else {
                break;
            };
            cursor = last.uid;
            for candidate in &batch {
                examined.push(candidate.message);
                if filters.is_empty() {
                    continue;
                }
                let recipients = if needs_recipients {
                    recipients_of(store, candidate)
                } else {
                    None
                };
                if let Some(filter) = filters
                    .iter()
                    .find(|it| matches(it, candidate, recipients.as_deref()))
                {
                    // Le premier qui correspond gagne, qu'il range tout de suite ou à la lecture :
                    // un message non lu pris par un filtre « une fois lu » n'est pas offert au
                    // suivant.
                    if filter.after_read && !candidate.seen {
                        waits.push((candidate.message, filter.id));
                    } else {
                        wanted.entry(filter.id).or_default().push(candidate.message);
                    }
                }
            }
            if batch.len() < BATCH {
                break;
            }
        }

        let mut outcomes = Vec::with_capacity(wanted.len());
        for (id, messages) in &wanted {
            let Some(filter) = filters.iter().find(|it| it.id == *id) else {
                continue;
            };
            let outcome = stage(store, filter, inbox.folder, messages, now, false)?;
            stats.staged += outcome.staged;
            stats.refused += u64::try_from(outcome.refused.len()).unwrap_or(u64::MAX);
            outcomes.push(FilterOutcome {
                filter: *id,
                moved: outcome.staged,
                refused: u64::try_from(outcome.refused.len()).unwrap_or(u64::MAX),
                last_refusal: outcome.refused.last().map(|it| it.1.clone()),
            });
        }
        if outcomes.iter().any(|it| it.moved > 0) && !stats.accounts.contains(&inbox.account) {
            stats.accounts.push(inbox.account);
        }
        stats.examined += u64::try_from(examined.len()).unwrap_or(u64::MAX);
        stats.waiting += u64::try_from(waits.len()).unwrap_or(u64::MAX);
        store.finish_filtering(
            inbox.folder,
            &examined,
            &waits,
            upto,
            validity,
            &outcomes,
            now,
        )?;
    }
    if stats.examined > 0 || stats.started > 0 || stats.settled > 0 {
        tracing::info!(
            examines = stats.examined,
            mis_en_file = stats.staged,
            refus = stats.refused,
            en_attente_de_lecture = stats.waiting,
            attentes_closes = stats.settled,
            boites_neuves = stats.started,
            "filtres appliqués"
        );
    }
    Ok(stats)
}

/// Tranche les décisions « une fois lu » d'une boîte de réception : ce qui a été lu part, ce qui
/// ne l'est pas attend encore, et **tout ce qui est douteux reste où il est** — la copie a quitté
/// la boîte, un geste a déjà demandé un déplacement, le filtre a été supprimé, mis en pause,
/// repassé « à l'arrivée », a perdu sa cible ou ne correspond plus après une modification.
///
/// Le filtre est relu à chaque passe, jamais mémorisé avec l'attente : c'est la règle telle
/// qu'elle est **au moment de ranger** qui décide.
fn settle_waits(
    store: &Store,
    inbox: crate::model::FolderId,
    account: AccountId,
    now: i64,
    stats: &mut FilterStats,
) -> Result<()> {
    if !store.has_filter_waits(inbox)? {
        return Ok(());
    }
    let filters: BTreeMap<FilterId, Filter> = store
        .filters(Some(account))?
        .into_iter()
        .map(|it| (it.id, it))
        .collect();
    let mut settled: Vec<MessageId> = Vec::new();
    let mut due: BTreeMap<FilterId, Vec<MessageId>> = BTreeMap::new();
    for wait in store.filter_waits(inbox)? {
        let Some(copy) = wait.copy.as_ref() else {
            settled.push(wait.message);
            continue;
        };
        let filter = filters
            .get(&wait.filter)
            .filter(|it| it.enabled && it.after_read && it.target.is_some());
        let Some(filter) = filter else {
            settled.push(wait.message);
            continue;
        };
        if wait.promised {
            settled.push(wait.message);
            continue;
        }
        if !copy.seen {
            continue;
        }
        let needs_recipients = filter
            .conditions
            .iter()
            .any(|c| c.field == Field::Recipients);
        let recipients = if needs_recipients {
            recipients_of(store, copy)
        } else {
            None
        };
        if matches(filter, copy, recipients.as_deref()) {
            due.entry(filter.id).or_default().push(wait.message);
        }
        settled.push(wait.message);
    }

    let mut outcomes = Vec::with_capacity(due.len());
    for (id, messages) in &due {
        let Some(filter) = filters.get(id) else {
            continue;
        };
        let outcome = stage(store, filter, inbox, messages, now, false)?;
        stats.staged += outcome.staged;
        stats.refused += u64::try_from(outcome.refused.len()).unwrap_or(u64::MAX);
        outcomes.push(FilterOutcome {
            filter: *id,
            moved: outcome.staged,
            refused: u64::try_from(outcome.refused.len()).unwrap_or(u64::MAX),
            last_refusal: outcome.refused.last().map(|it| it.1.clone()),
        });
    }
    if outcomes.iter().any(|it| it.moved > 0) && !stats.accounts.contains(&account) {
        stats.accounts.push(account);
    }
    if settled.is_empty() && outcomes.is_empty() {
        // Le cas de chaque synchronisation tant que des lettres attendent d'être lues : rien à
        // écrire, donc pas de transaction d'écriture — elle prendrait le verrou pour rien.
        return Ok(());
    }
    stats.settled += u64::try_from(settled.len()).unwrap_or(u64::MAX);
    store.finish_waits(inbox, &settled, &outcomes)
}

/// Applique un filtre à **toute** la boîte de réception de son compte, examinée ou non — le geste
/// « Appliquer à la boîte de réception ». À blanc, rien n'est écrit et le bilan dit combien de
/// messages partiraient.
///
/// Un filtre inactif s'applique aussi : c'est un geste, pas une arrivée.
///
/// **Un job, jamais une méthode servie en ligne** (`maild`, `Kind::FilterApply`) : une condition
/// sur les destinataires lit les en-têtes de chaque message, et le banc `measure-filters` a
/// mesuré plusieurs secondes sur une boîte de trente mille. `progress` porte le total — les
/// copies de la boîte — et l'annulation, regardée entre deux lots : une passe annulée n'a **rien**
/// écrit, la mise en file n'ayant lieu qu'après le dernier lot.
///
/// # Errors
///
/// [`Error::FilterRefused`] — filtre inconnu, cible disparue, compte sans boîte de réception —,
/// et les erreurs du store.
pub fn apply_now(
    store: &Store,
    id: FilterId,
    dry_run: bool,
    now: i64,
    progress: &crate::Progress,
) -> Result<Applied> {
    let filter = store.filter(id)?.ok_or_else(|| Error::FilterRefused {
        reason: "ce filtre n'existe plus".to_owned(),
    })?;
    if filter.target.is_none() {
        return Err(Error::FilterRefused {
            reason: "le dossier cible n'existe plus : choisissez-en un autre".to_owned(),
        });
    }
    let Some((inbox, matched)) = matching(store, &filter, progress)? else {
        return Ok(Applied::default());
    };
    let (now_due, unread) = split_by_reading(&filter, &matched);
    let outcome = stage(store, &filter, inbox, &now_due, now, dry_run)?;
    if !dry_run {
        // Un filtre « une fois lu » appliqué à l'existant se comporte comme si tout venait
        // d'arriver : ce qui est lu part, ce qui ne l'est pas attend sa lecture.
        let waits: Vec<(MessageId, FilterId)> = unread.iter().map(|it| (*it, id)).collect();
        store.wait_for_read(inbox, &waits, now)?;
        store.record_filter_outcomes(&[FilterOutcome {
            filter: id,
            moved: outcome.staged,
            refused: u64::try_from(outcome.refused.len()).unwrap_or(u64::MAX),
            last_refusal: outcome.refused.last().map(|it| it.1.clone()),
        }])?;
        tracing::info!(
            correspondent = matched.len(),
            mis_en_file = outcome.staged,
            refus = outcome.refused.len(),
            en_attente_de_lecture = unread.len(),
            "filtre appliqué à la main"
        );
    }
    Ok(Applied {
        matched: u64::try_from(matched.len()).unwrap_or(u64::MAX),
        waiting: u64::try_from(unread.len()).unwrap_or(u64::MAX),
        ..outcome
    })
}

/// Ce qui part tout de suite, et ce qui attend la lecture. Un filtre qui range à l'arrivée prend
/// tout, lu ou non.
///
/// Un filtre « une fois lu » **en pause** ne fait rien attendre : la passe des attentes laisse en
/// place ce qu'un filtre inactif a pris, et annoncer « N attendent d'être lus » promettrait un
/// rangement qui n'aura pas lieu. Ce qui est déjà lu part, puisque le geste le demande.
fn split_by_reading(filter: &Filter, matched: &[Matched]) -> (Vec<MessageId>, Vec<MessageId>) {
    let mut due = Vec::with_capacity(matched.len());
    let mut unread = Vec::new();
    for (message, seen) in matched {
        if filter.after_read && !seen {
            if filter.enabled {
                unread.push(*message);
            }
        } else {
            due.push(*message);
        }
    }
    (due, unread)
}

/// Compte ce qu'un filtre **pas encore écrit** prendrait dans la boîte de réception de son compte,
/// comme l'essai à blanc de [`apply_now`] le compterait une fois le filtre écrit. Le brouillon est
/// d'abord vérifié comme [`Store::save_filter`] le vérifierait : ce qui serait refusé à l'écriture
/// n'est pas compté.
///
/// **Rien n'est écrit, par construction** : la mise en file n'est demandée qu'à blanc, et aucune
/// ligne `filters` n'existe pour ce brouillon. C'est ce qui permet de dire « combien » avant qu'un
/// filtre existe — à quelqu'un qui doit décider de l'écrire.
///
/// # Errors
///
/// [`Error::FilterRefused`] pour un brouillon que l'écriture refuserait, ou un compte sans une
/// boîte de réception et une seule ; [`Error::Sqlite`].
pub fn count_draft(
    store: &Store,
    spec: &FilterSpec,
    now: i64,
    progress: &crate::Progress,
) -> Result<Applied> {
    let spec = store.check_filter(spec)?;
    let draft = Filter {
        id: FilterId(0),
        account: spec.account,
        name: spec.name,
        position: 0,
        enabled: spec.enabled,
        match_all: spec.match_all,
        conditions: spec.conditions,
        target: Some(spec.target),
        created_at: now,
        updated_at: now,
        moved: 0,
        refused: 0,
        last_refusal: None,
        after_read: spec.after_read.unwrap_or(false),
    };
    let Some((inbox, matched)) = matching(store, &draft, progress)? else {
        return Ok(Applied::default());
    };
    let (now_due, unread) = split_by_reading(&draft, &matched);
    let outcome = stage(store, &draft, inbox, &now_due, now, true)?;
    Ok(Applied {
        matched: u64::try_from(matched.len()).unwrap_or(u64::MAX),
        waiting: u64::try_from(unread.len()).unwrap_or(u64::MAX),
        ..outcome
    })
}

/// Les messages de la boîte de réception du compte de `filter` qui lui correspondent, examinés ou
/// non, chacun avec son drapeau « lu ». `None` : la passe a été annulée, la boîte est vide, ou
/// rien ne correspond — il n'y a rien à mettre en file.
fn matching(
    store: &Store,
    filter: &Filter,
    progress: &crate::Progress,
) -> Result<Option<(crate::model::FolderId, Vec<Matched>)>> {
    let inboxes = store.inboxes_to_filter(Some(filter.account))?;
    let [inbox] = inboxes.as_slice() else {
        return Err(Error::FilterRefused {
            reason: "le compte n'a pas une boîte de réception, et une seule".to_owned(),
        });
    };
    let Some(upto) = store.highest_uid(inbox.folder)? else {
        return Ok(None);
    };
    let needs_recipients = filter
        .conditions
        .iter()
        .any(|c| c.field == Field::Recipients);
    progress.set_total(store.copies_in(inbox.folder)?);

    let mut matched: Vec<Matched> = Vec::new();
    let mut cursor = 0;
    loop {
        if progress.is_cancelled() {
            return Ok(None);
        }
        let batch = store.filter_candidates(inbox.folder, cursor, upto, BATCH, false)?;
        progress.advance(u64::try_from(batch.len()).unwrap_or(u64::MAX));
        let Some(last) = batch.last() else {
            break;
        };
        cursor = last.uid;
        for candidate in &batch {
            let recipients = if needs_recipients {
                recipients_of(store, candidate)
            } else {
                None
            };
            if matches(filter, candidate, recipients.as_deref()) {
                matched.push((candidate.message, candidate.seen));
            }
        }
        if batch.len() < BATCH {
            break;
        }
    }
    if matched.is_empty() || progress.is_cancelled() {
        return Ok(None);
    }
    Ok(Some((inbox.folder, matched)))
}

/// Met en file les déplacements d'un filtre. Un refus de la demande **entière** — la cible n'est
/// plus dans le compte, par exemple — devient un refus de chaque message, pas une erreur : la
/// passe continue pour les autres filtres et les autres comptes.
fn stage(
    store: &Store,
    filter: &Filter,
    inbox: crate::model::FolderId,
    messages: &[MessageId],
    now: i64,
    dry_run: bool,
) -> Result<Applied> {
    let Some(target) = filter.target else {
        return Ok(Applied::default());
    };
    if messages.is_empty() {
        return Ok(Applied::default());
    }
    let request = MoveRequest {
        account: filter.account,
        from: Some(inbox),
        messages,
        to: Destination::Folder(target),
        filter: Some(filter.id),
    };
    match store.request_moves(&request, now, dry_run) {
        Ok(plan) => Ok(Applied {
            matched: 0,
            staged: u64::try_from(plan.staged.len()).unwrap_or(u64::MAX),
            refused: plan
                .refused
                .into_iter()
                .map(|it| (it.message, it.reason))
                .collect(),
            waiting: 0,
        }),
        Err(Error::MoveRefused { reason }) => Ok(Applied {
            matched: 0,
            staged: 0,
            refused: messages.iter().map(|it| (*it, reason.clone())).collect(),
            waiting: 0,
        }),
        Err(other) => Err(other),
    }
}

/// Vrai si le filtre correspond. Sans condition, jamais — le store en refuse l'écriture, et une
/// ligne qui en arriverait là ne doit rien déplacer.
#[must_use]
pub fn matches(
    filter: &Filter,
    candidate: &Candidate,
    recipients: Option<&[(String, String)]>,
) -> bool {
    if filter.conditions.is_empty() {
        return false;
    }
    let mut each = filter
        .conditions
        .iter()
        .map(|it| condition_holds(it.field, it.operator, &it.value, candidate, recipients));
    if filter.match_all {
        each.all(|it| it)
    } else {
        each.any(|it| it)
    }
}

fn condition_holds(
    field: Field,
    operator: Operator,
    value: &str,
    candidate: &Candidate,
    recipients: Option<&[(String, String)]>,
) -> bool {
    let value = value.trim().to_lowercase();
    if value.is_empty() {
        return false;
    }
    let person = |address: &str, name: &str| match operator {
        Operator::Is => address == value,
        Operator::EndsWith => address.ends_with(&value),
        Operator::Contains => address.contains(&value) || name.contains(&value),
    };
    match field {
        Field::From => {
            let address = candidate.from_addr.trim().to_lowercase();
            let name = candidate
                .from_name
                .as_deref()
                .unwrap_or_default()
                .to_lowercase();
            person(&address, &name)
        }
        Field::Recipients => recipients
            .unwrap_or_default()
            .iter()
            .any(|(address, name)| person(address, name)),
        Field::Subject => {
            let subject = candidate.subject.trim().to_lowercase();
            match operator {
                Operator::Is => subject == value,
                Operator::Contains => subject.contains(&value),
                Operator::EndsWith => subject.ends_with(&value),
            }
        }
    }
}

/// Les destinataires d'un candidat, lus dans les en-têtes de son blob — au plus
/// [`HEADER_LIMIT`] octets. `None` si le blob ne se lit pas ou n'a pas d'en-têtes.
fn recipients_of(store: &Store, candidate: &Candidate) -> Option<Recipients> {
    let reader = store.blobs().open(candidate.blob).ok()?;
    let head = header_prefix(reader)?;
    recipients_in(&head)
}

/// Lit les en-têtes d'un flux : jusqu'à la première ligne vide, ou [`HEADER_LIMIT`] octets.
fn header_prefix(reader: impl Read) -> Option<Vec<u8>> {
    let mut head = Vec::with_capacity(4096);
    reader
        .take(HEADER_LIMIT as u64)
        .read_to_end(&mut head)
        .ok()?;
    if let Some(end) = find(&head, b"\r\n\r\n") {
        head.truncate(end + 4);
    } else if let Some(end) = find(&head, b"\n\n") {
        head.truncate(end + 2);
    }
    Some(head)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Les adresses et noms de `To` et `Cc`, repliés. Ce qui n'est pas une adresse — une valeur sans
/// arobase — garde son texte comme nom : la leçon de `From:`, une valeur malformée n'est pas une
/// adresse.
fn recipients_in(head: &[u8]) -> Option<Recipients> {
    let parsed = mail_parser::MessageParser::default().parse_headers(head)?;
    let mut out = Vec::new();
    for list in [parsed.to(), parsed.cc()].into_iter().flatten() {
        for addr in list.iter() {
            let address = addr.address().unwrap_or_default().trim().to_lowercase();
            let name = addr.name().unwrap_or_default().to_lowercase();
            if address.contains('@') {
                out.push((address, name));
            } else {
                out.push((String::new(), format!("{name} {address}").trim().to_owned()));
            }
        }
    }
    Some(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::model::BlobHash;
    use crate::store::filters::Condition;

    fn candidate(from: &str, name: Option<&str>, subject: &str) -> Candidate {
        Candidate {
            uid: 1,
            message: MessageId(1),
            from_addr: from.to_owned(),
            from_name: name.map(str::to_owned),
            subject: subject.to_owned(),
            blob: BlobHash::from_bytes([0; 32]),
            seen: false,
        }
    }

    fn filter(match_all: bool, conditions: &[(Field, Operator, &str)]) -> Filter {
        Filter {
            id: FilterId(1),
            account: AccountId(1),
            name: "essai".to_owned(),
            position: 0,
            enabled: true,
            match_all,
            conditions: conditions
                .iter()
                .map(|(field, operator, value)| Condition {
                    field: *field,
                    operator: *operator,
                    value: (*value).to_owned(),
                })
                .collect(),
            target: Some(crate::model::FolderId(2)),
            created_at: 0,
            updated_at: 0,
            moved: 0,
            refused: 0,
            last_refusal: None,
            after_read: false,
        }
    }

    #[test]
    fn a_sender_is_compared_without_case_unicode_included() {
        let it = candidate("eloise@exemple.fr", Some("Éloïse Martin"), "Bonjour");
        let by_name = filter(true, &[(Field::From, Operator::Contains, "ÉLOÏSE")]);
        assert!(matches(&by_name, &it, None));
        let by_address = filter(true, &[(Field::From, Operator::Is, "Eloise@Exemple.FR")]);
        assert!(matches(&by_address, &it, None));
        // Contrôle inverse : « est » porte sur l'adresse, jamais sur le nom.
        let is_name = filter(true, &[(Field::From, Operator::Is, "Éloïse Martin")]);
        assert!(!matches(&is_name, &it, None));
    }

    #[test]
    fn ends_with_is_a_suffix_and_the_at_sign_names_the_domain() {
        let near = candidate("lettre@nonexemple.fr", None, "x");
        let domain = filter(true, &[(Field::From, Operator::EndsWith, "@exemple.fr")]);
        assert!(
            !matches(&domain, &near, None),
            "@exemple.fr a pris nonexemple.fr"
        );
        let bare = filter(true, &[(Field::From, Operator::EndsWith, "exemple.fr")]);
        assert!(
            matches(&bare, &near, None),
            "un suffixe nu prend le voisin, comme Thunderbird"
        );
        let exact = candidate("lettre@exemple.fr", None, "x");
        assert!(matches(&domain, &exact, None));
    }

    #[test]
    fn all_needs_every_condition_and_any_needs_one() {
        let it = candidate("a@exemple.fr", None, "Facture de décembre");
        let both = [
            (Field::From, Operator::Is, "a@exemple.fr"),
            (Field::Subject, Operator::Contains, "devis"),
        ];
        assert!(!matches(&filter(true, &both), &it, None));
        assert!(matches(&filter(false, &both), &it, None));
    }

    #[test]
    fn a_filter_without_conditions_matches_nothing() {
        let it = candidate("a@exemple.fr", None, "x");
        assert!(!matches(&filter(true, &[]), &it, None));
        assert!(!matches(&filter(false, &[]), &it, None));
    }

    #[test]
    fn recipients_are_read_from_to_and_cc_and_not_from_bcc() {
        let head = b"From: x@ailleurs.fr\r\nTo: Liste <liste@exemple.fr>\r\n\
                     Cc: \"Durand, Paul\" <paul@exemple.fr>\r\nBcc: cache@exemple.fr\r\n\r\n";
        let found = recipients_in(head).unwrap();
        let it = candidate("x@ailleurs.fr", None, "x");
        let liste = filter(
            true,
            &[(Field::Recipients, Operator::Is, "liste@exemple.fr")],
        );
        assert!(matches(&liste, &it, Some(&found)));
        let paul = filter(true, &[(Field::Recipients, Operator::Contains, "durand")]);
        assert!(matches(&paul, &it, Some(&found)));
        let cache = filter(
            true,
            &[(Field::Recipients, Operator::Is, "cache@exemple.fr")],
        );
        assert!(!matches(&cache, &it, Some(&found)), "une copie cachée lue");
    }

    #[test]
    fn malformed_recipients_match_nothing_and_do_not_panic() {
        let cases: [&[u8]; 5] = [
            b"To: <<<@>>>\r\n\r\n",
            b"To: \"non ferme <a@b.c>\r\n\r\n",
            b"To: sans-arobase\r\n\r\n",
            b"To: =?utf-8?B?!!!?= <a@exemple.fr>\r\n\r\n",
            b"\xff\xfe\x00To: a@exemple.fr\r\n\r\n",
        ];
        let it = candidate("x@ailleurs.fr", None, "x");
        let rule = filter(true, &[(Field::Recipients, Operator::Is, "sans-arobase")]);
        for head in cases {
            let found = recipients_in(head).unwrap_or_default();
            assert!(
                !matches(&rule, &it, Some(&found)),
                "une valeur sans arobase prise pour une adresse : {head:?}"
            );
        }
        // Sans destinataires lisibles, une condition sur eux ne correspond pas.
        assert!(!matches(&rule, &it, None));
    }

    #[test]
    fn a_header_prefix_stops_at_the_blank_line_and_at_the_limit() {
        let message = b"To: a@exemple.fr\r\n\r\nTo: corps@exemple.fr\r\n".to_vec();
        let head = header_prefix(message.as_slice()).unwrap();
        assert_eq!(head, b"To: a@exemple.fr\r\n\r\n");
        let found = recipients_in(&head).unwrap();
        assert_eq!(found, vec![("a@exemple.fr".to_owned(), String::new())]);

        let mut huge = b"Subject: x\r\n".to_vec();
        huge.extend(std::iter::repeat_n(b'a', HEADER_LIMIT * 2));
        let head = header_prefix(huge.as_slice()).unwrap();
        assert_eq!(
            head.len(),
            HEADER_LIMIT,
            "le flux a été lu au-delà de la borne"
        );
    }
}
