//! `mail move` : déplacer des messages chez le serveur — vers un dossier, la corbeille, ou un
//! dossier à créer. `docs/design-deplacement.md`.
//!
//! ## Ce que la commande ne fait pas
//!
//! **Elle ne supprime rien.** « Supprimer » est `--trash` : un déplacement vers la corbeille du
//! compte. Ni purge de boîte, ni corbeille vidée — rien de ce qui ne se rattrape pas.
//!
//! ## L'ordre est celui de `mail send`
//!
//! Le geste est **écrit et validé** avant qu'une commande ne parte : les lignes de la file des
//! déplacements, puis un passage de synchronisation du compte, qui pousse et relit. Un `Ctrl-C`
//! entre les deux ne perd rien — le passage suivant, d'où qu'il vienne, poussera. Le bilan se lit
//! **dans le store après le passage**, jamais dans ce que la commande croit avoir fait.
//!
//! `--dry-run` ouvre le store **en lecture** et n'ouvre aucune connexion : la liste affichée est
//! celle que l'écriture produirait, calculée par la même fonction.

use anyhow::{Context, Result, bail};
use camino::Utf8PathBuf;
use mailcore::store::moves::{Destination, MovePlan, MoveRequest, MoveState, MoveTarget};
use mailcore::{AccountId, Folder, FolderId, MessageId, Store};
use serde_json::json;

use mailapi::human;

/// Ce que l'utilisateur a demandé.
#[derive(Debug)]
pub struct Request<'a> {
    /// Le compte.
    pub account: i64,
    /// Le dossier source, par son chemin.
    pub from: Option<&'a str>,
    /// Le dossier cible, par son chemin.
    pub to: Option<&'a str>,
    /// La corbeille du compte.
    pub trash: bool,
    /// Créer la cible si elle n'existe pas.
    pub create: bool,
    /// Tous les messages de la source.
    pub all: bool,
    /// Lister sans rien écrire.
    pub dry_run: bool,
    /// Les messages, tels que `mail search` les affiche.
    pub ids: &'a [i64],
}

/// Le geste, en local : écrit les lignes, pousse par un passage de synchronisation, et dit ce
/// que le store en sait ensuite. Rend faux si quelque chose a été refusé ou attend.
///
/// # Errors
///
/// Un store illisible, un compte ou un dossier inconnu, une demande que le store refuse entière.
pub fn run(root: Option<&Utf8PathBuf>, request: &Request<'_>) -> Result<bool> {
    let root = crate::store_root(root)?;
    // **En lecture pour `--dry-run`** : ni la base ni son `-wal` ne bougent, et un store d'une
    // version plus ancienne est refusé au lieu d'être migré.
    let store = if request.dry_run {
        super::open_reader(Some(&root))?
    } else {
        super::open_existing(Some(&root))?
    };

    let account = AccountId(request.account);
    let folders: Vec<Folder> = store
        .folders()?
        .into_iter()
        .filter(|it| it.account == account)
        .collect();
    if folders.is_empty() {
        bail!(
            "le compte #{} n'a aucun dossier — `mail account list`, puis `mail sync`",
            request.account
        );
    }
    let from = request
        .from
        .map(|path| folder_by_path(&folders, path))
        .transpose()?;
    let to = destination(&folders, request)?;
    let messages: Vec<MessageId> = if request.all {
        let from = from.context("`--all` demande `--from`")?;
        store.messages_with_copies(from)?
    } else {
        request.ids.iter().copied().map(MessageId).collect()
    };
    if messages.is_empty() {
        println!("Aucun message à déplacer.");
        return Ok(true);
    }

    let plan = store
        .request_moves(
            &MoveRequest {
                account,
                from,
                messages: &messages,
                to,
                filter: None,
            },
            now(),
            request.dry_run,
        )
        .map_err(|source| match source {
            mailcore::Error::MoveRefused { reason } => anyhow::anyhow!("{}", for_terminal(&reason)),
            other => anyhow::Error::new(other),
        })?;

    show_plan(&store, &folders, &plan, request.dry_run)?;
    if request.dry_run || plan.staged.is_empty() {
        return Ok(plan.refused.is_empty());
    }

    // La poussée : un passage de synchronisation du compte — le même que `mail sync`, donc la
    // même fonction que le job du démon. Il pousse avant de relire.
    println!();
    println!("Poussée vers le serveur…");
    let synced = super::sync::run(Some(&root), Some(request.account))?;

    // Le bilan **depuis le store** : une ligne disparue est faite, une ligne restante dit son
    // état et sa phrase.
    let (done, pending) = tally(&plan.staged, &store.all_moves()?);
    println!();
    println!("Déplacés           {done}");
    for row in &pending {
        println!(
            "  #{:<5} {}  {}",
            row.id.0,
            state_label(row.state),
            row.last_error
                .as_deref()
                .map_or_else(|| "en attente du passage suivant".to_owned(), for_terminal)
        );
    }
    Ok(synced && plan.refused.is_empty() && pending.is_empty())
}

/// La phrase d'un refus, avec l'option de `mail move` qui en sort.
///
/// Le store et la poussée écrivent des phrases sans option : une coquille les affiche aussi. C'est
/// donc le terminal qui ajoute la sienne — en local comme contre un démon, qui rend la même phrase.
fn for_terminal(reason: &str) -> String {
    use mailcore::store::moves as store;
    use mailsync::moves as push;
    let option = if [push::NO_TARGET, push::TARGET_GONE].contains(&reason) {
        "--create"
    } else if reason == push::MARKED_DELETED {
        "--retry"
    } else if [push::COPY_UNVERIFIED, push::COPY_NOT_FOUND].contains(&reason) {
        "--cancel"
    } else if reason == store::SEVERAL_SOURCES {
        "--from"
    } else if [store::NO_TRASH, store::SEVERAL_TRASHES].contains(&reason) {
        "--to"
    } else {
        // Le reste peut porter ce qu'un serveur a répondu.
        return human::line(reason);
    };
    format!("{reason} (`mail move {option}`)")
}

/// Le bilan d'un geste après la poussée : les messages déplacés, et les lignes qui restent.
///
/// **Par message, pas par UID.** Une ligne désigne une copie par son UID, et le passage peut
/// l'avoir reposée sous un autre — un dossier renuméroté, `reattach_moves` : comparée par UID, elle
/// était comptée « déplacée » alors qu'elle attendait. Et un message à deux copies dans la source
/// a deux lignes, mais c'est **un** message déplacé — le compte que le geste affiche.
fn tally(
    staged: &[mailcore::store::moves::Planned],
    left: &[mailcore::store::moves::Move],
) -> (usize, Vec<mailcore::store::moves::Move>) {
    let mut asked: Vec<(FolderId, MessageId)> =
        staged.iter().map(|it| (it.folder, it.message)).collect();
    asked.sort_by_key(|(folder, message)| (folder.0, message.0));
    asked.dedup();
    let pending: Vec<mailcore::store::moves::Move> = left
        .iter()
        .filter(|it| asked.contains(&(it.folder, it.message)))
        .cloned()
        .collect();
    let done = asked
        .iter()
        .filter(|key| !pending.iter().any(|row| (row.folder, row.message) == **key))
        .count();
    (done, pending)
}

/// `mail move --pending` : la file, refus compris.
///
/// # Errors
///
/// Un store illisible.
pub fn pending(root: Option<&Utf8PathBuf>) -> Result<()> {
    let store = super::open_reader(root)?;
    let rows = store.all_moves()?;
    if rows.is_empty() {
        println!("Aucun déplacement en attente.");
        return Ok(());
    }
    let folders = store.folders()?;
    println!(
        "{:<6} {:<10} {:<24} {:<24} sujet",
        "n°", "état", "depuis", "vers"
    );
    for row in &rows {
        let subject = store
            .message(row.message)?
            .map(|it| it.subject)
            .unwrap_or_default();
        println!(
            "{:<6} {:<10} {:<24} {:<24} {}",
            row.id.0,
            row.state.as_str(),
            truncate(&path_of(&folders, row.folder), 24),
            truncate(&target_label(&folders, &row.target), 24),
            truncate(&subject, 50)
        );
        if let Some(error) = &row.last_error {
            println!("       {}", for_terminal(error));
        }
    }
    Ok(())
}

/// `mail move --cancel <n>` : retire une ligne **pas commencée**, ou une ligne copiée dont la
/// copie n'a pas été retrouvée — le message revient alors dans la source, et la phrase dit qu'une
/// copie peut rester dans la cible.
///
/// # Errors
///
/// Un store illisible, ou une ligne qui n'est plus annulable.
pub fn cancel(root: Option<&Utf8PathBuf>, id: i64) -> Result<()> {
    let store = super::open_existing(root)?;
    let id = mailcore::store::moves::MoveId(id);
    let state = store.move_by_id(id)?.map(|it| it.state);
    match store.cancel_move_saying(id)? {
        Some(MoveState::Copied) => {
            println!("{}", copy_may_remain(id.0));
            return Ok(());
        }
        Some(_) => {
            println!("Déplacement #{} annulé : le message reste où il est.", id.0);
            return Ok(());
        }
        None => {}
    }
    match state {
        None => bail!("aucun déplacement #{}", id.0),
        Some(MoveState::Copied) => bail!(
            "le déplacement #{} est {} et sa copie est connue : chaque passage reprend à la \
             purge, il ne s'annule pas — `mail move --pending` dit où il en est",
            id.0,
            state_label(MoveState::Copied)
        ),
        Some(state) => bail!(
            "le déplacement #{} est {} : la poussée l'a pris, il ne s'annule plus",
            id.0,
            state_label(state)
        ),
    }
}

/// La phrase d'une annulation qui retire une ligne `copied` : le message revient, **et une copie
/// peut exister dans la cible** — le serveur a dit avoir copié, sans dire où. Composée à un seul
/// endroit, pour le store local comme pour le démon.
fn copy_may_remain(id: i64) -> String {
    format!(
        "Déplacement #{id} annulé : le message revient dans le dossier source. Le serveur avait \
         dit l'avoir copié sans dire où, et la copie n'a pas été retrouvée : une copie peut \
         exister dans la cible — à supprimer à la main si elle y est."
    )
}

/// `mail move --retry <n>` : remet en file une ligne **refusée**, puis pousse.
///
/// # Errors
///
/// Un store illisible, ou une ligne qui n'est pas refusée.
pub fn retry(root: Option<&Utf8PathBuf>, id: i64) -> Result<bool> {
    retry_with(root, id, |root, account| {
        super::sync::run(Some(root), Some(account))
    })
}

/// [`retry`], la poussée donnée par l'appelant.
fn retry_with(
    root: Option<&Utf8PathBuf>,
    id: i64,
    push: impl FnOnce(&Utf8PathBuf, i64) -> Result<bool>,
) -> Result<bool> {
    let root = crate::store_root(root)?;
    let store = super::open_existing(Some(&root))?;
    let id = mailcore::store::moves::MoveId(id);
    let Some(row) = store.move_by_id(id)? else {
        bail!("aucun déplacement #{}", id.0);
    };
    if !store.retry_move(id, now())? {
        bail!(
            "le déplacement #{} est {} : seul un refus se relance — un refus n'a rien laissé \
             chez le serveur, les autres états si",
            id.0,
            state_label(row.state)
        );
    }
    let account = store
        .folders()?
        .into_iter()
        .find(|it| it.id == row.folder)
        .map(|it| it.account.0)
        .context("le dossier source a disparu du store")?;
    println!("Déplacement #{} remis en file.", id.0);
    let synced = push(&root, account)?;
    // Le verdict vient de la ligne, pas de la synchronisation : un second refus du serveur ne la
    // fait pas échouer. Cherchée par message, son numéro peut avoir changé.
    let left = store
        .all_moves()?
        .into_iter()
        .find(|it| (it.folder, it.message) == (row.folder, row.message));
    if let Some(left) = &left {
        println!(
            "Déplacement #{} {} : {}",
            left.id.0,
            state_label(left.state),
            left.last_error
                .as_deref()
                .map_or_else(|| "en attente du passage suivant".to_owned(), human::line)
        );
    }
    Ok(synced && left.is_none())
}

/// Le geste contre un démon : `messages.move`, puis le suivi de la synchronisation. Rend faux si un
/// message a été refusé.
///
/// # Errors
///
/// Un démon injoignable, un compte ou un dossier inconnu, un refus du démon.
pub fn remote(daemon: &str, request: &Request<'_>) -> Result<bool> {
    if request.dry_run {
        bail!(
            "`--dry-run` lit le store sans l'écrire ni rien ouvrir : il n'a de sens qu'en local, \
             sur la machine du démon"
        );
    }
    let mut client = super::remote::connect(daemon)?;
    let accounts: Vec<mailapi::dto::Account> = client.typed("accounts.list", json!({}))?;
    let name = accounts
        .iter()
        .find(|it| it.id == request.account)
        .map(|it| it.name.clone())
        .with_context(|| format!("aucun compte #{} chez le démon", request.account))?;
    let folders: Vec<mailapi::dto::Folder> = client.typed("folders.list", json!({}))?;
    let find = |path: &str| -> Result<i64> {
        folders
            .iter()
            .find(|it| it.account == name && it.path == path)
            .map(|it| it.id)
            .with_context(|| format!("aucun dossier « {path} » dans ce compte"))
    };
    if request.all {
        bail!("`--all` ne passe pas par le démon : nommer les messages");
    }
    let mut params = json!({ "account": request.account, "ids": request.ids });
    if let Some(from) = request.from {
        params["folder"] = json!(find(from)?);
    }
    match (request.to, request.trash, request.create) {
        (Some(to), false, true) => params["create"] = json!(to),
        (Some(to), false, false) => params["to"] = json!(find(to)?),
        (None, true, false) => params["trash"] = json!(true),
        _ => bail!("une seule cible : `--to <dossier>` ou `--trash`"),
    }
    let moved: mailapi::dto::Moved = client.typed("messages.move", params)?;
    println!("Mis en file         {}", moved.staged.len());
    for refusal in &moved.refused {
        println!(
            "Refusé  #{:<6} {}",
            refusal.message,
            for_terminal(&refusal.reason)
        );
    }
    match moved.job {
        Some(job) => {
            println!("Synchronisation     tâche #{job}, `mail daemon status` pour la suivre")
        }
        None if moved.staged.is_empty() => {}
        None => println!("Synchronisation     déjà en file : elle poussera"),
    }
    Ok(moved.refused.is_empty())
}

/// `--pending`, `--cancel`, `--retry` contre un démon.
///
/// # Errors
///
/// Un démon injoignable, une ligne qui ne s'annule ou ne se relance pas.
pub fn remote_queue(daemon: &str, cancel: Option<i64>, retry: Option<i64>) -> Result<()> {
    let mut client = super::remote::connect(daemon)?;
    if let Some(id) = cancel {
        let answer = client.call("moves.cancel", json!({ "id": id }))?;
        if answer["cancelled"] != json!(true) {
            bail!(
                "le déplacement #{id} ne s'annule plus : la poussée l'a pris, ou il n'existe pas"
            );
        }
        if answer["copy_may_exist"] == json!(true) {
            println!("{}", copy_may_remain(id));
        } else {
            println!("Déplacement #{id} annulé.");
        }
        return Ok(());
    }
    if let Some(id) = retry {
        let answer = client.call("moves.retry", json!({ "id": id }))?;
        if answer["retried"] != json!(true) {
            bail!("le déplacement #{id} n'est pas refusé : seul un refus se relance");
        }
        println!("Déplacement #{id} remis en file.");
        return Ok(());
    }
    let rows: Vec<mailapi::dto::Move> = client.typed("moves.list", json!({}))?;
    if rows.is_empty() {
        println!("Aucun déplacement en attente.");
    }
    for row in rows {
        println!(
            "#{:<6} {:<10} dossier {} → {}",
            row.id,
            row.state,
            row.folder,
            row.target.map_or_else(
                || format!("à créer : {}", row.create.unwrap_or_default()),
                |it| format!("dossier {it}")
            )
        );
        if let Some(error) = row.last_error {
            println!("        {}", for_terminal(&error));
        }
    }
    Ok(())
}

/// Un dossier du compte par son chemin, tel que `mail account list` et la coquille l'affichent.
fn folder_by_path(folders: &[Folder], path: &str) -> Result<FolderId> {
    let path = path.trim_matches('/');
    folders
        .iter()
        .find(|it| it.path == path)
        .map(|it| it.id)
        .with_context(|| format!("aucun dossier « {path} » dans ce compte"))
}

/// La cible demandée. **Une seule** : clap le garantit, et ceci le revérifie.
fn destination(folders: &[Folder], request: &Request<'_>) -> Result<Destination> {
    match (request.to, request.trash, request.create) {
        (None, true, false) => Ok(Destination::Trash),
        // Un chemin existant sous `--create` est résolu par le store : rien n'est créé.
        (Some(path), false, true) => Ok(Destination::Create(path.to_owned())),
        (Some(path), false, false) => match folder_by_path(folders, path) {
            Ok(folder) => Ok(Destination::Folder(folder)),
            Err(_) => bail!(
                "aucun dossier « {} » dans ce compte — `--create` pour le créer chez le serveur",
                path.trim_matches('/')
            ),
        },
        _ => bail!("une seule cible : `--to <dossier>` ou `--trash`"),
    }
}

/// Ce qui partirait, ou partira : source, UID, date, expéditeur, sujet, cible ; et les refus.
fn show_plan(store: &Store, folders: &[Folder], plan: &MovePlan, dry_run: bool) -> Result<()> {
    if dry_run {
        println!("Essai à blanc : rien n'est écrit, aucune connexion n'est ouverte.");
        println!();
    }
    if !plan.staged.is_empty() {
        println!(
            "{:<20} {:>6}  {:<10} {:<24} {:<30} vers",
            "depuis", "UID", "date", "expéditeur", "sujet"
        );
    }
    for row in &plan.staged {
        let item = store.message(row.message)?;
        let (date, from, subject) = item.map_or_else(
            || (String::new(), String::new(), String::new()),
            |it| (day(it.date), it.from_addr, it.subject),
        );
        println!(
            "{:<20} {:>6}  {:<10} {:<24} {:<30} {}",
            truncate(&path_of(folders, row.folder), 20),
            row.uid,
            date,
            truncate(&from, 24),
            truncate(&subject, 30),
            human::line(&target_label(folders, &row.target))
        );
    }
    for refusal in &plan.refused {
        println!(
            "Refusé  #{:<6} {}",
            refusal.message.0,
            for_terminal(&refusal.reason)
        );
    }
    println!();
    println!(
        "{} {}, {} refusé(s)",
        if dry_run {
            "Partiraient"
        } else {
            "Mis en file"
        },
        plan.staged.len(),
        plan.refused.len()
    );
    Ok(())
}

fn path_of(folders: &[Folder], folder: FolderId) -> String {
    folders
        .iter()
        .find(|it| it.id == folder)
        .map_or_else(|| format!("#{}", folder.0), |it| it.path.clone())
}

fn target_label(folders: &[Folder], target: &MoveTarget) -> String {
    match target {
        MoveTarget::Folder(folder) => path_of(folders, *folder),
        MoveTarget::Create(path) => format!("{path} (créé s'il manque chez le serveur)"),
    }
}

fn state_label(state: MoveState) -> &'static str {
    match state {
        MoveState::Pending => "en attente",
        MoveState::Moving => "en cours (MOVE)",
        MoveState::Copying => "en cours (COPY)",
        MoveState::Copied => "copié, purge en attente",
        MoveState::Refused => "refusé",
    }
}

/// La date d'un message, au jour près, en UTC.
fn day(unix: i64) -> String {
    let days = unix.div_euclid(86_400);
    // L'algorithme civil de Howard Hinnant : jour depuis 1970 → (année, mois, jour).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Un texte reçu, réduit à une colonne.
fn truncate(text: &str, width: usize) -> String {
    let text = human::line(text);
    if text.chars().count() <= width {
        return text;
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |it| i64::try_from(it.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mailcore::{BlobHash, FolderKind, MessageFlags, NewMessage, RemoteCopy, SyncState};

    #[test]
    fn a_day_is_read_in_utc() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(1_700_000_000), "2023-11-14");
        assert_eq!(day(951_782_400), "2000-02-29");
    }

    /// Un store jetable : une réception synchronisée avec une copie serveur, une corbeille.
    fn store() -> (tempfile::TempDir, Utf8PathBuf, i64, i64) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        let account = writer
            .upsert_imap_account(
                "compte",
                &mailcore::Server {
                    host: "imap.exemple.invalid".to_owned(),
                    port: 993,
                    username: "compte@exemple.fr".to_owned(),
                    auth: mailcore::AuthKind::Password,
                    security: mailcore::Security::Tls,
                },
            )
            .unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let trash = writer
            .upsert_folder(account, "Corbeille", FolderKind::Trash)
            .unwrap();
        for (folder, validity) in [(inbox, 1_000), (trash, 2_000)] {
            writer
                .set_sync_state(
                    folder,
                    &SyncState {
                        uidvalidity: Some(validity),
                        ..SyncState::default()
                    },
                )
                .unwrap();
        }
        let (message, _) = writer
            .insert_message(&NewMessage {
                blob: BlobHash::of(b"un message"),
                rfc822_id: None,
                date: 1_700_000_000,
                from_addr: "a@b.c",
                from_name: None,
                subject: "sujet",
                size: 10,
                has_attachments: false,
            })
            .unwrap();
        writer
            .record_copy(&RemoteCopy {
                folder: inbox,
                uid: 3,
                message,
                flags: MessageFlags::empty(),
                modseq: None,
            })
            .unwrap();
        writer
            .insert_ref(message, inbox, 1_700_000_000, MessageFlags::empty())
            .unwrap();
        writer.commit().unwrap();
        (dir, root, account.0, message.0)
    }

    fn request<'a>(account: i64, ids: &'a [i64], dry_run: bool) -> Request<'a> {
        Request {
            account,
            from: None,
            to: None,
            trash: true,
            create: false,
            all: false,
            dry_run,
            ids,
        }
    }

    #[test]
    fn a_dry_run_writes_nothing_and_says_it_would_move() {
        let (_dir, root, account, message) = store();
        let ids = [message];

        assert!(run(Some(&root), &request(account, &ids, true)).unwrap());

        let store = Store::open_reader(&root).unwrap();
        assert!(
            store.all_moves().unwrap().is_empty(),
            "l'essai à blanc a écrit"
        );
    }

    /// Un écran affiche ces phrases telles quelles ; le terminal y retrouve l'option.
    #[test]
    fn a_refusal_names_an_option_only_at_the_terminal() {
        use mailcore::store::moves as store;
        use mailsync::moves as push;
        for (reason, option) in [
            (push::NO_TARGET, "--create"),
            (push::TARGET_GONE, "--create"),
            (push::MARKED_DELETED, "--retry"),
            (push::COPY_UNVERIFIED, "--cancel"),
            (push::COPY_NOT_FOUND, "--cancel"),
            (store::SEVERAL_SOURCES, "--from"),
            (store::NO_TRASH, "--to"),
            (store::SEVERAL_TRASHES, "--to"),
        ] {
            assert!(!reason.contains("--"), "{reason}");
            assert!(!reason.contains("mail move"), "{reason}");
            assert!(for_terminal(reason).contains(option), "{reason}");
        }
        assert_eq!(for_terminal("quota plein"), "quota plein");
        assert!(!for_terminal("quota\u{1b}[2J plein").contains('\u{1b}'));
    }

    #[test]
    fn an_unknown_target_names_create_and_a_known_one_resolves() {
        let (_dir, root, account, message) = store();
        let ids = [message];
        let mut wanted = request(account, &ids, true);
        wanted.trash = false;
        wanted.to = Some("Archives");
        let error = run(Some(&root), &wanted).unwrap_err().to_string();
        assert!(error.contains("--create"), "{error}");

        wanted.create = true;
        assert!(
            run(Some(&root), &wanted).unwrap(),
            "un dossier à créer est refusé"
        );
    }

    #[test]
    fn a_dry_run_on_an_older_store_names_the_command_that_migrates_and_migrates_nothing() {
        // **Une vraie base d'avant**, montée par les pas de migration jusqu'au schéma précédent —
        // la leçon du lecteur MCP : réécrire `user_version` d'un store à jour ne se migrerait pas.
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let older = mailcore::store::migrations::SCHEMA_VERSION - 1;
        {
            let conn = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
            mailcore::store::db::apply_pragmas(&conn).unwrap();
            mailcore::store::migrations::apply_up_to(&conn, older).unwrap();
        }
        let ids = [1];

        let error = format!(
            "{:#}",
            run(Some(&root), &request(1, &ids, true)).unwrap_err()
        );

        assert!(error.contains("mail doctor"), "{error}");
        assert!(error.contains("recompilez"), "{error}");
        let conn = rusqlite::Connection::open(root.join("index.sqlite")).unwrap();
        let version: u32 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, older, "l'essai à blanc a migré le store");
    }

    #[test]
    fn the_summary_counts_messages_and_follows_a_row_reposed_under_another_uid() {
        use mailcore::store::moves::{Move, MoveId, Planned};
        let (inbox, trash) = (FolderId(1), FolderId(2));
        let planned = |uid, message| Planned {
            folder: inbox,
            uid,
            message: MessageId(message),
            target: MoveTarget::Folder(trash),
        };
        // Le message 10 a deux copies dans la source ; le 11, une ; le 12, une.
        let staged = [
            planned(3, 10),
            planned(4, 10),
            planned(5, 11),
            planned(6, 12),
        ];
        // Le passage a renuméroté la source : la ligne du 11 attend sous l'UID 40.
        let left = [Move {
            id: MoveId(1),
            folder: inbox,
            uid: 40,
            uidvalidity: 9,
            message: MessageId(11),
            target: MoveTarget::Folder(trash),
            state: MoveState::Pending,
            asked_at: 1,
            tried_at: None,
            last_error: None,
            witness: None,
            copied: None,
            filter: None,
        }];

        let (done, pending) = tally(&staged, &left);

        assert_eq!(
            done, 2,
            "deux messages déplacés : le 10, une fois, et le 12"
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].message, MessageId(11));
    }

    #[test]
    fn cancel_and_retry_say_why_they_cannot() {
        let (_dir, root, account, message) = store();
        let store = Store::open(&root).unwrap();
        let ids = [MessageId(message)];
        store
            .request_moves(
                &MoveRequest {
                    account: AccountId(account),
                    from: None,
                    messages: &ids,
                    to: Destination::Trash,
                    filter: None,
                },
                1,
                false,
            )
            .unwrap();
        let row = store.all_moves().unwrap().remove(0);
        // Une ligne en attente ne se relance pas : seul un refus se relance.
        let error = retry(Some(&root), row.id.0).unwrap_err().to_string();
        assert!(error.contains("seul un refus"), "{error}");
        // Elle s'annule, une fois.
        cancel(Some(&root), row.id.0).unwrap();
        let error = cancel(Some(&root), row.id.0).unwrap_err().to_string();
        assert!(error.contains("aucun déplacement"), "{error}");
        assert!(store.all_moves().unwrap().is_empty());
    }

    /// Le serveur refuse une seconde fois, et la synchronisation elle-même s'est bien passée.
    #[test]
    fn a_retry_refused_again_is_not_a_success() {
        let (_dir, root, account, message) = store();
        let store = Store::open(&root).unwrap();
        store
            .request_moves(
                &MoveRequest {
                    account: AccountId(account),
                    from: None,
                    messages: &[MessageId(message)],
                    to: Destination::Trash,
                    filter: None,
                },
                1,
                false,
            )
            .unwrap();
        let id = store.all_moves().unwrap()[0].id;
        let refuse = || {
            let rows = store.all_moves().unwrap();
            assert_eq!(store.refuse_moves(&rows, "non", 2).unwrap(), 1);
        };
        refuse();
        let again = retry_with(Some(&root), id.0, |_, _| {
            refuse();
            Ok(true)
        });
        assert!(!again.unwrap());
        // La ligne partie, c'est un succès.
        let done = retry_with(Some(&root), id.0, |_, _| {
            store.cancel_move_saying(id)?;
            Ok(true)
        });
        assert!(done.unwrap());
    }

    /// Une ligne copiée s'annule tant qu'aucune copie n'est désignée, et la phrase dit qu'une
    /// copie peut rester ; avec une copie connue, le refus dit pourquoi.
    #[test]
    fn a_copied_row_cancels_only_without_a_known_copy_and_says_a_copy_may_remain() {
        use mailcore::store::moves::CopiedAs;

        let (_dir, root, account, message) = store();
        let store = Store::open(&root).unwrap();
        let ids = [MessageId(message)];
        for copy in [
            None,
            Some(CopiedAs {
                uid: 7,
                uidvalidity: 2_000,
            }),
        ] {
            store
                .request_moves(
                    &MoveRequest {
                        account: AccountId(account),
                        from: None,
                        messages: &ids,
                        to: Destination::Trash,
                        filter: None,
                    },
                    1,
                    false,
                )
                .unwrap();
            let rows = store.all_moves().unwrap();
            let claimed = store
                .claim_moves(&rows, MoveState::Copying, None, 2)
                .unwrap();
            store.mark_copied(&[(claimed[0].id, copy)], 3).unwrap();
            let id = claimed[0].id.0;

            match copy {
                None => {
                    cancel(Some(&root), id).unwrap();
                    assert!(store.all_moves().unwrap().is_empty());
                }
                Some(_) => {
                    let error = cancel(Some(&root), id).unwrap_err().to_string();
                    assert!(error.contains("copie est connue"), "{error}");
                    assert_eq!(store.all_moves().unwrap().len(), 1);
                }
            }
        }
        assert!(copy_may_remain(4).contains("une copie peut exister dans la cible"));
    }
}
