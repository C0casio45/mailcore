//! Ranger depuis une interface : archiver, corbeille, déplacer, par lots, et **annuler**.
//!
//! Conception du 2026-12-22. Le moteur est celui de [`crate::store::moves`] — la même planification,
//! la même écriture, la même poussée. Ce module n'ajoute que ce qu'une interface a de plus qu'une
//! commande : désigner un rôle plutôt qu'un dossier, mélanger les comptes, et revenir en arrière.
//!
//! ## Le délai d'annulation est dans la ligne
//!
//! Un geste écrit sa ligne tout de suite, avec `asked_at` = maintenant + [`HOLD`]. La poussée ne la
//! voit pas avant ([`Move::held`](crate::store::moves::Move::held)) ; la liste l'a déjà quittée.
//! Annuler pendant ce temps supprime une ligne dont le serveur n'a jamais entendu parler.
//!
//! ## C'est le store qui décide ce que devient une annulation
//!
//! Jamais l'horloge du client : le bouton peut être cliqué à la dixième seconde. [`Store::undo_moves`]
//! reçoit le **reçu** du geste et regarde, dans une transaction immédiate, où en est chaque message :
//!
//! | ce qu'il trouve | ce qu'il fait |
//! |---|---|
//! | une ligne pas commencée, ou refusée | la supprime : [`Undone::restored`] |
//! | une ligne `copied` dont la copie est inconnue | la supprime, et le dit : [`Undone::copy_may_exist`] |
//! | une ligne prise par la poussée | **rien** : [`Undone::busy`] |
//! | une ligne vers une autre cible | rien, un geste plus récent l'a remplacée : [`Undone::superseded`] |
//! | plus de ligne, le message est encore dans l'origine | rien à faire : [`Undone::restored`] |
//! | plus de ligne, une copie connue dans la cible | le déplacement inverse : [`Undone::returning`] |
//! | plus de ligne, pas encore de copie dans la cible | rien : [`Undone::unseen`] |
//! | l'origine est en cours de remoisson, plus de ligne | le retient, et ne dit pas « rendu » : [`Undone::busy`] |
//!
//! **Présenter deux fois le même reçu est sans danger**, et c'est l'usage prévu : `busy` et `unseen`
//! se redemandent, `returning` se redemande jusqu'à `restored`.

use std::collections::{HashMap, HashSet};

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::model::{AccountId, Folder, FolderId, FolderKind, MessageId};
use crate::store::Store;
use crate::store::moves::{
    COLUMNS, Destination, IN_PROGRESS, MARKED_DELETED, Move, MoveId, MovePlan, MoveRequest,
    MoveState, MoveTarget, UNDONE, cancel_row, collect_moves, plan_moves, row_of, stage,
};

/// Combien de temps un geste reste annulable sans que le serveur en sache rien, en secondes.
///
/// Le service le rend à chaque geste (`messages.file`) : un client qui l'écrirait en dur mentirait
/// le jour où il change.
pub const HOLD: i64 = 10;

/// Le plus de messages par geste, et par annulation. Au-delà, un refus net : un lot tient le verrou
/// de la boîte le temps de s'écrire.
pub const FILE_LIMIT: usize = 1_000;

/// À partir de quand un déplacement qui n'est pas parti mérite d'être montré, en secondes.
pub const LATE: i64 = 120;

/// Un rôle, quand l'utilisateur dit « archive » et pas quel dossier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Le dossier d'archive.
    Archive,
    /// La corbeille.
    Trash,
    /// Les indésirables.
    Junk,
    /// La boîte de réception.
    Inbox,
}

impl Role {
    /// Son nom dans l'API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Trash => "trash",
            Self::Junk => "junk",
            Self::Inbox => "inbox",
        }
    }

    /// Relit un nom. `None` : ce n'est pas un rôle qu'on range.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Archive, Self::Trash, Self::Junk, Self::Inbox]
            .into_iter()
            .find(|it| it.as_str() == name)
    }

    /// Pourquoi il faut choisir, et que rien n'a bougé. Écrite pour être affichée telle quelle.
    const fn undecided(self, several: bool) -> &'static str {
        match (self, several) {
            (Self::Archive, false) => {
                "Ce compte n'a pas de dossier d'archive : choisissez où ranger. Rien n'a été déplacé."
            }
            (Self::Archive, true) => {
                "Ce compte a plusieurs dossiers d'archive : choisissez lequel. Rien n'a été déplacé."
            }
            (Self::Trash, false) => {
                "Ce compte n'a pas de corbeille : choisissez où ranger. Rien n'a été déplacé."
            }
            (Self::Trash, true) => {
                "Ce compte a plusieurs corbeilles : choisissez laquelle. Rien n'a été déplacé."
            }
            (Self::Junk, false) => {
                "Ce compte n'a pas de dossier d'indésirables : choisissez où ranger. Rien n'a été \
                 déplacé."
            }
            (Self::Junk, true) => {
                "Ce compte a plusieurs dossiers d'indésirables : choisissez lequel. Rien n'a été \
                 déplacé."
            }
            (Self::Inbox, false) => {
                "Ce compte n'a pas de boîte de réception : choisissez où ranger. Rien n'a été déplacé."
            }
            (Self::Inbox, true) => {
                "Ce compte a plusieurs boîtes de réception : choisissez laquelle. Rien n'a été \
                 déplacé."
            }
        }
    }

    const fn kind(self) -> FolderKind {
        match self {
            Self::Archive => FolderKind::Archive,
            Self::Trash => FolderKind::Trash,
            Self::Junk => FolderKind::Junk,
            Self::Inbox => FolderKind::Inbox,
        }
    }
}

/// D'où part un message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Origin {
    /// Le dossier affiché.
    Folder(FolderId),
    /// L'accueil : **toutes** les boîtes de réception qui l'ont, chacune dans son compte. N'en
    /// ranger qu'une ferait revenir la ligne aussitôt.
    Inboxes,
    /// Une recherche, un fil : la ligne ne dit pas son dossier. Les boîtes de réception d'abord ;
    /// sinon le seul dossier qui l'a ; sinon un refus.
    Anywhere,
}

/// Où il va.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Le dossier de ce rôle, dans le compte de chaque message. Il en faut **exactement un**.
    Role(Role),
    /// Un dossier, donc un compte.
    Folder(FolderId),
    /// Un dossier à créer s'il n'existe pas chez le serveur.
    Create {
        /// Le compte.
        account: AccountId,
        /// Son chemin, séparé par `/`.
        path: String,
    },
}

/// Un message dans un dossier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Place {
    /// Le message.
    pub message: MessageId,
    /// Le dossier.
    pub folder: FolderId,
}

/// Ce qu'un geste a pris, et de quoi l'annuler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    /// Le message, dans son dossier d'origine.
    pub place: Place,
    /// La cible.
    pub to: MoveTarget,
    /// Combien de copies partent de ce dossier. L'annulation n'en ramène pas plus : la cible en
    /// avait peut-être déjà une.
    pub copies: u32,
}

/// Pourquoi un message n'a pas été pris. Une interface choisit son geste là-dessus, jamais en lisant
/// la phrase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefusalCode {
    /// Le dossier n'est plus dans le store.
    FolderGone,
    /// Aucune copie chez le serveur : un message importé.
    LocalOnly,
    /// Le message n'est plus dans ce dossier.
    NotHere,
    /// La cible est dans un autre compte.
    OtherAccount,
    /// Le message est dans plusieurs dossiers, et rien ne dit lequel ranger.
    Ambiguous,
    /// Il y est déjà.
    SameFolder,
    /// Dossier jamais synchronisé : aucun UID n'y est sûr.
    NeverSynced,
    /// La poussée l'a déjà pris.
    InProgress,
    /// Un autre client l'a marqué supprimé.
    MarkedDeleted,
    /// Gmail : archiver n'est pas encore disponible.
    GmailArchive,
    /// Le serveur a refusé le retour.
    Server,
    /// Autre raison ; la phrase la dit.
    Other,
}

impl RefusalCode {
    /// Son nom dans l'API.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FolderGone => "folder_gone",
            Self::LocalOnly => "local_only",
            Self::NotHere => "not_here",
            Self::OtherAccount => "other_account",
            Self::Ambiguous => "ambiguous",
            Self::SameFolder => "same_folder",
            Self::NeverSynced => "never_synced",
            Self::InProgress => "in_progress",
            Self::MarkedDeleted => "marked_deleted",
            Self::GmailArchive => "gmail_archive",
            Self::Server => "server",
            Self::Other => "other",
        }
    }

    /// La phrase, écrite pour être affichée telle quelle : aucun nom de commande, aucun nom de
    /// dossier.
    const fn sentence(self) -> &'static str {
        match self {
            Self::FolderGone => "Ce dossier n'existe plus.",
            Self::LocalOnly => {
                "Ce message n'existe que dans mailcore : il n'est pas chez le fournisseur."
            }
            Self::NotHere => "Ce message n'est plus dans ce dossier.",
            Self::OtherAccount => {
                "Ce dossier est dans un autre compte : un message ne change pas de compte."
            }
            Self::Ambiguous => {
                "Ce message est dans plusieurs dossiers : ouvrez-le depuis celui à ranger."
            }
            Self::SameFolder => "Ce message est déjà dans ce dossier.",
            Self::NeverSynced => {
                "Ce dossier n'a pas encore été synchronisé : réessayez après la synchronisation."
            }
            Self::InProgress => {
                "Ce message est déjà en cours de rangement : attendez que ce soit terminé."
            }
            Self::MarkedDeleted => {
                "Un autre logiciel de courrier a marqué ce message comme supprimé : retirez cette \
                 marque là-bas avant de le ranger."
            }
            Self::GmailArchive => {
                "L'archivage Gmail n'est pas encore disponible. Rien n'a été déplacé."
            }
            Self::Server => "Le fournisseur a refusé ce déplacement.",
            Self::Other => "Ce message n'a pas pu être rangé.",
        }
    }
}

/// Un message qui n'a pas été pris.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRefusal {
    /// Le message.
    pub message: MessageId,
    /// Le dossier visé, quand il y en a un.
    pub folder: Option<FolderId>,
    /// La raison.
    pub code: RefusalCode,
    /// Sa phrase.
    pub reason: String,
}

impl FileRefusal {
    fn new(message: MessageId, folder: Option<FolderId>, code: RefusalCode) -> Self {
        Self {
            message,
            folder,
            code,
            reason: code.sentence().to_owned(),
        }
    }
}

/// Un compte dont le rôle demandé ne désigne pas un dossier et un seul : **rien n'a bougé** pour ses
/// messages, l'utilisateur choisit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undecided {
    /// Le compte.
    pub account: AccountId,
    /// Le rôle cherché.
    pub role: Role,
    /// Les dossiers qui pourraient convenir. Vide : aucun.
    pub candidates: Vec<FolderId>,
    /// Les messages qui attendent la réponse.
    pub messages: Vec<MessageId>,
    /// La phrase à montrer.
    pub reason: String,
}

/// Ce qu'un geste a donné.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filed {
    /// Ce qui est pris, à rendre tel quel à [`Store::undo_moves`].
    pub receipt: Vec<Receipt>,
    /// Ce qui ne l'est pas.
    pub refused: Vec<FileRefusal>,
    /// Les comptes sans dossier évident.
    pub undecided: Vec<Undecided>,
    /// Les exemplaires reçus sur un autre compte que celui du dossier choisi : ils restent.
    pub elsewhere: Vec<Place>,
    /// Les comptes à synchroniser.
    pub accounts: Vec<AccountId>,
}

/// Ce qu'une annulation a donné, message par message. Voir le module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Undone {
    /// De nouveau dans l'origine.
    pub restored: Vec<Place>,
    /// Le déplacement inverse est en file.
    pub returning: Vec<Place>,
    /// La poussée tient la ligne : redemander.
    pub busy: Vec<Place>,
    /// La copie n'a pas encore été vue dans la cible : redemander après une synchronisation.
    pub unseen: Vec<Place>,
    /// Un geste plus récent a remplacé celui-ci.
    pub superseded: Vec<Place>,
    /// Parmi [`Self::restored`], ceux dont une copie peut rester dans la cible.
    pub copy_may_exist: Vec<Place>,
    /// Le retour est impossible, avec sa raison.
    pub refused: Vec<FileRefusal>,
    /// Les comptes à synchroniser : pour les retours, et pour voir les copies pas encore vues.
    pub accounts: Vec<AccountId>,
    /// Ceux dont l'origine est en cours de remoisson. Une synchronisation **en cours** leur suffit :
    /// c'est sa fin qu'on attend.
    pub remaking: Vec<AccountId>,
}

/// Une ligne que l'utilisateur doit voir : refusée, ou pas partie depuis [`LATE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attention {
    /// La ligne.
    pub row: Move,
    /// Le sujet du message.
    pub subject: String,
    /// L'adresse de l'expéditeur.
    pub from_addr: String,
    /// Son nom.
    pub from_name: Option<String>,
}

/// Les dossiers, lus une fois par geste.
struct Folders {
    all: HashMap<FolderId, (Folder, bool)>,
}

impl Folders {
    fn read(tx: &Transaction<'_>) -> Result<Self> {
        let mut statement = tx.prepare_cached(
            "SELECT id, account_id, path, kind, uidvalidity IS NOT NULL FROM folders",
        )?;
        let all = statement
            .query_map([], |row| {
                let id = FolderId(row.get(0)?);
                Ok((
                    id,
                    (
                        Folder {
                            id,
                            account: AccountId(row.get(1)?),
                            path: row.get(2)?,
                            kind: FolderKind::from_str_lossy(&row.get::<_, String>(3)?),
                        },
                        row.get(4)?,
                    ),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Self { all })
    }

    fn get(&self, id: FolderId) -> Option<&Folder> {
        self.all.get(&id).map(|it| &it.0)
    }

    fn synced(&self, id: FolderId) -> bool {
        self.all.get(&id).is_some_and(|it| it.1)
    }

    fn is_inbox(&self, id: FolderId) -> bool {
        self.get(id).is_some_and(|it| it.kind == FolderKind::Inbox)
    }

    fn in_account(&self, id: FolderId, account: AccountId) -> bool {
        self.get(id).is_some_and(|it| it.account == account)
    }

    /// « Tous les messages » de Gmail, reconnu à son rôle et à son nom : le store ne garde pas les
    /// attributs du `LIST`. Ne sert qu'à **refuser** ou à lever une ambiguïté, jamais à autoriser —
    /// la poussée tranche avec le `LIST` du passage (`GMAIL_VIEW`).
    fn is_gmail_all(&self, id: FolderId) -> bool {
        self.get(id).is_some_and(|it| {
            it.kind == FolderKind::Archive
                && (it.path.starts_with("[Gmail]/") || it.path.starts_with("[Google Mail]/"))
        })
    }

    /// Les dossiers d'un rôle dans un compte, par numéro.
    fn of_kind(&self, account: AccountId, kind: FolderKind) -> Vec<FolderId> {
        let mut found: Vec<FolderId> = self
            .all
            .values()
            .filter(|(it, _)| it.account == account && it.kind == kind)
            .map(|(it, _)| it.id)
            .collect();
        found.sort_unstable_by_key(|it| it.0);
        found
    }

    fn at_path(&self, account: AccountId, path: &str) -> Option<FolderId> {
        self.all
            .values()
            .find(|(it, _)| it.account == account && it.path == path)
            .map(|(it, _)| it.id)
    }

    /// Le dossier qu'une cible désigne, s'il existe dans le store.
    fn resolve(&self, account: AccountId, to: &MoveTarget) -> Option<FolderId> {
        match to {
            MoveTarget::Folder(id) => Some(*id).filter(|it| self.get(*it).is_some()),
            MoveTarget::Create(path) => self.at_path(account, path),
        }
    }

    /// Le chemin à demander pour un dossier à créer. Chez un serveur qui range **tout** sous la
    /// boîte de réception, un dossier à la racine est refusé.
    fn path_to_create(&self, account: AccountId, path: &str) -> String {
        let path = path.trim_matches('/');
        let Some(inbox) = self
            .of_kind(account, FolderKind::Inbox)
            .into_iter()
            .find_map(|it| self.get(it))
        else {
            return path.to_owned();
        };
        let prefix = format!("{}/", inbox.path);
        let mut others = self
            .all
            .values()
            .filter(|(it, _)| it.account == account && it.kind != FolderKind::Inbox)
            .peekable();
        let nested = others.peek().is_some() && others.all(|(it, _)| it.path.starts_with(&prefix));
        if nested && !path.is_empty() && !path.starts_with(&prefix) {
            format!("{prefix}{path}")
        } else {
            path.to_owned()
        }
    }
}

/// Les dossiers à vider d'un message, ou la raison de n'en toucher aucun.
fn sources(
    folders: &Folders,
    copies: &[(FolderId, bool)],
    from: Origin,
    only: Option<AccountId>,
) -> std::result::Result<Vec<FolderId>, RefusalCode> {
    if let Origin::Folder(folder) = from {
        if folders.get(folder).is_none() {
            return Err(RefusalCode::FolderGone);
        }
        if copies.is_empty() {
            return Err(RefusalCode::LocalOnly);
        }
        if !copies.iter().any(|it| it.0 == folder) {
            return Err(RefusalCode::NotHere);
        }
        if only.is_some_and(|it| !folders.in_account(folder, it)) {
            return Err(RefusalCode::OtherAccount);
        }
        return Ok(vec![folder]);
    }
    if copies.is_empty() {
        return Err(RefusalCode::LocalOnly);
    }
    let reachable: Vec<(FolderId, bool)> = copies
        .iter()
        .copied()
        .filter(|it| only.is_none_or(|account| folders.in_account(it.0, account)))
        .collect();
    if reachable.is_empty() {
        return Err(RefusalCode::OtherAccount);
    }
    let (inboxes, others): (Vec<_>, Vec<_>) =
        reachable.into_iter().partition(|it| folders.is_inbox(it.0));
    if !inboxes.is_empty() {
        return Ok(shown_first(inboxes));
    }
    if from == Origin::Inboxes {
        return Err(RefusalCode::NotHere);
    }
    // Un message de Gmail est toujours aussi dans « Tous les messages » : cette vue ne compte que si
    // elle est seule.
    let real: Vec<(FolderId, bool)> = others
        .iter()
        .copied()
        .filter(|it| !folders.is_gmail_all(it.0))
        .collect();
    match shown_first(if real.is_empty() { others } else { real }).as_slice() {
        [one] => Ok(vec![*one]),
        _ => Err(RefusalCode::Ambiguous),
    }
}

/// Ceux que la liste montre encore ; à défaut, tous.
///
/// Un exemplaire déjà promis ailleurs n'est pas repris par un geste sur une autre ligne. Et quand
/// **tous** le sont, c'est la même demande refaite — la réponse s'était perdue : elle doit rendre
/// le même reçu, pas un refus.
fn shown_first(found: Vec<(FolderId, bool)>) -> Vec<FolderId> {
    let shown: Vec<FolderId> = found.iter().filter(|it| it.1).map(|it| it.0).collect();
    if shown.is_empty() {
        found.into_iter().map(|it| it.0).collect()
    } else {
        shown
    }
}

/// Traduit un refus de la planification, écrit pour la ligne de commande.
fn translated(message: MessageId, folder: FolderId, reason: String) -> FileRefusal {
    if reason == IN_PROGRESS {
        FileRefusal::new(message, Some(folder), RefusalCode::InProgress)
    } else if reason == MARKED_DELETED {
        FileRefusal::new(message, Some(folder), RefusalCode::MarkedDeleted)
    } else {
        FileRefusal {
            message,
            folder: Some(folder),
            code: RefusalCode::Other,
            reason,
        }
    }
}

fn too_many(count: usize) -> Result<()> {
    if count > FILE_LIMIT {
        return Err(Error::MoveRefused {
            reason: format!(
                "{FILE_LIMIT} messages au plus à la fois ({count} demandés). Rien n'a été déplacé."
            ),
        });
    }
    Ok(())
}

fn remember(accounts: &mut Vec<AccountId>, account: AccountId) {
    if !accounts.contains(&account) {
        accounts.push(account);
    }
}

impl Store {
    /// Une transaction **immédiate** : ces fonctions lisent avant d'écrire. Différée, elle échouerait
    /// sans attendre devant un autre écrivain.
    fn immediate(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?)
    }

    /// Range des messages, tous comptes confondus, en **une** transaction. Rien ne part avant
    /// `now + hold`.
    ///
    /// Un message est pris, refusé avec sa raison, ou laissé à la décision de l'utilisateur ; les
    /// autres n'en dépendent pas. La même demande refaite remplace ses propres lignes et rend le même
    /// reçu.
    ///
    /// # Errors
    ///
    /// [`Error::MoveRefused`] quand la demande entière est impossible — plus de [`FILE_LIMIT`]
    /// messages, cible disparue, nom à créer invalide — : rien n'est écrit. [`Error::Sqlite`] sinon.
    pub fn file_messages(
        &self,
        items: &[(MessageId, Origin)],
        to: &Target,
        now: i64,
        hold: i64,
    ) -> Result<Filed> {
        too_many(items.len())?;
        let tx = self.immediate()?;
        let folders = Folders::read(&tx)?;
        let only = match to {
            Target::Role(_) => None,
            Target::Folder(id) => Some(
                folders
                    .get(*id)
                    .ok_or_else(|| Error::MoveRefused {
                        reason: RefusalCode::FolderGone.sentence().to_owned(),
                    })?
                    .account,
            ),
            Target::Create { account, .. } => Some(*account),
        };

        let mut filed = Filed::default();
        // Par dossier source et cible, dans l'ordre de la demande : la planification prend une cible
        // et une source à la fois.
        let mut groups: Vec<(FolderId, Destination, Vec<MessageId>)> = Vec::new();
        let mut index: HashMap<FolderId, usize> = HashMap::new();
        let mut seen: HashSet<Place> = HashSet::new();
        let mut copies = tx.prepare_cached(
            "SELECT DISTINCT u.folder_id,
                    NOT EXISTS (SELECT 1 FROM moves m
                                 WHERE m.folder_id = u.folder_id AND m.message_id = u.message_id
                                   AND m.state <> 'refused')
               FROM remote_uids u WHERE u.message_id = ?1 ORDER BY u.folder_id",
        )?;
        for &(message, from) in items {
            let found: Vec<(FolderId, bool)> = copies
                .query_map(params![message.0], |row| {
                    Ok((FolderId(row.get(0)?), row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let named = match from {
                Origin::Folder(folder) => Some(folder),
                Origin::Inboxes | Origin::Anywhere => None,
            };
            let picked = match sources(&folders, &found, from, only) {
                Ok(picked) => picked,
                Err(code) => {
                    filed.refused.push(FileRefusal::new(message, named, code));
                    continue;
                }
            };
            if let (Some(account), None) = (only, named) {
                filed.elsewhere.extend(
                    found
                        .iter()
                        .filter(|it| {
                            it.1 && folders.is_inbox(it.0) && !folders.in_account(it.0, account)
                        })
                        .map(|it| Place {
                            message,
                            folder: it.0,
                        }),
                );
            }
            for folder in picked {
                if !seen.insert(Place { message, folder }) {
                    continue;
                }
                let refuse = |code| FileRefusal::new(message, Some(folder), code);
                if !folders.synced(folder) {
                    filed.refused.push(refuse(RefusalCode::NeverSynced));
                    continue;
                }
                let destination = match destination(&folders, folder, to) {
                    Ok(it) => it,
                    Err(Blocked::Refused(code)) => {
                        filed.refused.push(refuse(code));
                        continue;
                    }
                    Err(Blocked::Undecided {
                        account,
                        role,
                        candidates,
                    }) => {
                        match filed.undecided.iter_mut().find(|it| it.account == account) {
                            Some(it) => {
                                if !it.messages.contains(&message) {
                                    it.messages.push(message);
                                }
                            }
                            None => filed.undecided.push(Undecided {
                                account,
                                role,
                                reason: role.undecided(!candidates.is_empty()).to_owned(),
                                candidates,
                                messages: vec![message],
                            }),
                        }
                        continue;
                    }
                };
                // Une source n'a qu'une cible par demande : un compte, un rôle.
                let at = *index.entry(folder).or_insert_with(|| {
                    groups.push((folder, destination, Vec::new()));
                    groups.len() - 1
                });
                groups[at].2.push(message);
            }
        }
        drop(copies);

        for (folder, to, messages) in groups {
            let Some(account) = folders.get(folder).map(|it| it.account) else {
                continue;
            };
            let plan = plan_moves(
                &tx,
                &MoveRequest {
                    account,
                    from: Some(folder),
                    messages: &messages,
                    to,
                    filter: None,
                },
            )?;
            let plan = stage(&tx, plan, now.saturating_add(hold), None)?;
            if !plan.staged.is_empty() {
                remember(&mut filed.accounts, account);
            }
            filed.receipt.extend(receipts(&plan));
            filed.refused.extend(
                plan.refused
                    .into_iter()
                    .map(|it| translated(it.message, folder, it.reason)),
            );
        }
        tx.commit()?;
        // Des nombres, jamais un nom : `docs/PRIVACY.md` §8 quater.
        tracing::info!(
            pris = filed.receipt.len(),
            refus = filed.refused.len(),
            comptes = filed.accounts.len(),
            sans_dossier = filed.undecided.len(),
            "rangement mis en file"
        );
        Ok(filed)
    }

    /// Annule un geste, d'après son reçu. Voir le tableau du module : chaque message est tranché
    /// séparément, en une transaction pour le lot.
    ///
    /// Un retour vers une boîte de réception pose le drapeau des filtres, comme tout geste qui y
    /// ramène un message : sans lui, un filtre emporterait ce qu'on vient de retenir.
    ///
    /// # Errors
    ///
    /// [`Error::MoveRefused`] au-delà de [`FILE_LIMIT`], [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn undo_moves(&self, receipt: &[Receipt], now: i64) -> Result<Undone> {
        // Un message de l'accueil peut avoir une entrée par boîte de réception : la borne est celle
        // des **messages**, comme au geste.
        let messages: HashSet<MessageId> = receipt.iter().map(|it| it.place.message).collect();
        too_many(messages.len())?;
        let tx = self.immediate()?;
        let folders = Folders::read(&tx)?;
        let mut undone = Undone::default();
        let mut seen: HashSet<Place> = HashSet::new();
        for entry in receipt {
            if seen.insert(entry.place) {
                undo_one(&tx, &folders, entry, now, &mut undone)?;
            }
        }
        tx.commit()?;
        tracing::info!(
            annules = undone.restored.len(),
            en_retour = undone.returning.len(),
            en_cours = undone.busy.len(),
            pas_vus = undone.unseen.len(),
            remplaces = undone.superseded.len(),
            refus = undone.refused.len(),
            "rangement annulé"
        );
        Ok(undone)
    }

    /// Les échéances des lignes pas commencées, par compte. Celles qui sont à venir disent quand
    /// demander une synchronisation.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn move_deadlines(&self) -> Result<Vec<(AccountId, i64)>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT DISTINCT f.account_id, m.asked_at
               FROM moves m JOIN folders f ON f.id = m.folder_id
              WHERE m.state = 'pending' ORDER BY m.asked_at",
        )?;
        let rows = statement.query_map([], |row| Ok((AccountId(row.get(0)?), row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Les lignes à montrer : refusées, ou pas parties depuis [`LATE`].
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn moves_needing_attention(&self, now: i64) -> Result<Vec<Attention>> {
        const WHERE: &str = "state = 'refused' OR asked_at <= ?1";
        let late = now.saturating_sub(LATE);
        let mut rows = self.connection().prepare_cached(&format!(
            "SELECT {COLUMNS} FROM moves WHERE {WHERE} ORDER BY id"
        ))?;
        let rows = collect_moves(rows.query_map(params![late], row_of)?)?;
        let mut message = self
            .connection()
            .prepare_cached("SELECT subject, from_addr, from_name FROM messages WHERE id = ?1")?;
        rows.into_iter()
            .map(|row| {
                let (subject, from_addr, from_name) = message
                    .query_row(params![row.message.0], |it| {
                        Ok((it.get(0)?, it.get(1)?, it.get(2)?))
                    })?;
                Ok(Attention {
                    row,
                    subject,
                    from_addr,
                    from_name,
                })
            })
            .collect()
    }

    /// [`Store::cancel_move_saying`] pour un groupe, en une transaction. Rend les lignes retirées,
    /// avec l'état qu'elles avaient.
    ///
    /// # Errors
    ///
    /// Comme [`Store::cancel_move_saying`].
    pub fn cancel_moves(&self, ids: &[MoveId]) -> Result<Vec<(MoveId, MoveState)>> {
        let tx = self.immediate()?;
        let mut cancelled = Vec::new();
        for &id in ids {
            if let Some(state) = cancel_row(&tx, id)? {
                cancelled.push((id, state));
            }
        }
        tx.commit()?;
        Ok(cancelled)
    }

    /// [`Store::retry_move`] pour un groupe, en une transaction. Rend les lignes relancées et leur
    /// compte.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn retry_moves(&self, ids: &[MoveId], now: i64) -> Result<Vec<(MoveId, AccountId)>> {
        let tx = self.immediate()?;
        let mut retried = Vec::new();
        for &id in ids {
            let account: Option<i64> = tx
                .prepare_cached(
                    "SELECT f.account_id FROM moves m JOIN folders f ON f.id = m.folder_id
                      WHERE m.id = ?1",
                )?
                .query_row(params![id.0], |row| row.get(0))
                .optional()?;
            if let Some(account) = account
                && self.retry_move(id, now)?
            {
                retried.push((id, AccountId(account)));
            }
        }
        tx.commit()?;
        Ok(retried)
    }
}

/// Ce qui empêche de ranger depuis un dossier.
enum Blocked {
    Refused(RefusalCode),
    Undecided {
        account: AccountId,
        role: Role,
        candidates: Vec<FolderId>,
    },
}

/// La cible d'un message qui part de `source`.
fn destination(
    folders: &Folders,
    source: FolderId,
    to: &Target,
) -> std::result::Result<Destination, Blocked> {
    let Some(from) = folders.get(source) else {
        return Err(Blocked::Refused(RefusalCode::FolderGone));
    };
    let target = match to {
        Target::Folder(id) => *id,
        Target::Create { account, path } => {
            let path = folders.path_to_create(*account, path);
            if path == from.path {
                return Err(Blocked::Refused(RefusalCode::SameFolder));
            }
            return Ok(Destination::Create(path));
        }
        Target::Role(role) => {
            let found = folders.of_kind(from.account, role.kind());
            match found.as_slice() {
                [one] => *one,
                // Déjà rangé, dans l'un des dossiers de ce rôle : rien à demander.
                many if many.contains(&source) => {
                    return Err(Blocked::Refused(RefusalCode::SameFolder));
                }
                _ => {
                    return Err(Blocked::Undecided {
                        account: from.account,
                        role: *role,
                        candidates: found,
                    });
                }
            }
        }
    };
    if target == source {
        return Err(Blocked::Refused(RefusalCode::SameFolder));
    }
    if folders.is_gmail_all(target) {
        return Err(Blocked::Refused(RefusalCode::GmailArchive));
    }
    Ok(Destination::Folder(target))
}

/// Une entrée par message : une ligne par copie, un seul reçu.
fn receipts(plan: &MovePlan) -> Vec<Receipt> {
    let mut out: Vec<Receipt> = Vec::new();
    let mut index: HashMap<Place, usize> = HashMap::new();
    for row in &plan.staged {
        let place = Place {
            message: row.message,
            folder: row.folder,
        };
        let at = *index.entry(place).or_insert_with(|| {
            out.push(Receipt {
                place,
                to: row.target.clone(),
                copies: 0,
            });
            out.len() - 1
        });
        out[at].copies += 1;
    }
    out
}

/// Les lignes d'un message dans un dossier source.
fn rows_at(tx: &Transaction<'_>, folder: FolderId, message: MessageId) -> Result<Vec<Move>> {
    let mut statement = tx.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM moves WHERE folder_id = ?1 AND message_id = ?2 ORDER BY id"
    ))?;
    let rows = statement.query_map(params![folder.0, message.0], row_of)?;
    collect_moves(rows)
}

fn copies_at(tx: &Transaction<'_>, folder: FolderId, message: MessageId) -> Result<u32> {
    Ok(tx
        .prepare_cached(
            "SELECT count(*) FROM remote_uids WHERE folder_id = ?1 AND message_id = ?2",
        )?
        .query_row(params![folder.0, message.0], |row| row.get(0))?)
}

fn undo_one(
    tx: &Transaction<'_>,
    folders: &Folders,
    entry: &Receipt,
    now: i64,
    undone: &mut Undone,
) -> Result<()> {
    let place = entry.place;
    let Some(origin) = folders.get(place.folder) else {
        undone.refused.push(FileRefusal::new(
            place.message,
            None,
            RefusalCode::FolderGone,
        ));
        return Ok(());
    };
    let refuse = |code| FileRefusal::new(place.message, Some(place.folder), code);
    let target = folders.resolve(origin.account, &entry.to);
    if target.is_some_and(|it| !folders.in_account(it, origin.account)) {
        undone.refused.push(refuse(RefusalCode::OtherAccount));
        return Ok(());
    }

    // 1. Le geste n'est pas fini : ses lignes sont encore là.
    let rows = rows_at(tx, place.folder, place.message)?;
    let ours = |row: &Move| {
        row.target == entry.to
            || target.is_some() && folders.resolve(origin.account, &row.target) == target
    };
    if rows.iter().any(|it| !ours(it)) {
        undone.superseded.push(place);
        return Ok(());
    }
    if rows.iter().any(|it| !it.cancellable()) {
        undone.busy.push(place);
        return Ok(());
    }
    for row in &rows {
        // La condition est aussi dans le `WHERE`, comme pour `Store::cancel_move` — même si la
        // transaction immédiate interdit déjà qu'une ligne ait bougé depuis sa lecture.
        tx.prepare_cached(
            "DELETE FROM moves
              WHERE id = ?1 AND (state IN ('pending', 'refused')
                                 OR (state = 'copied' AND copied_uid IS NULL))",
        )?
        .execute(params![row.id.0])?;
    }
    let mut copy_may_exist = rows.iter().any(|it| it.state == MoveState::Copied);

    // 2. Combien de copies manquent encore à l'origine. Aucune : c'est fini.
    let left = copies_at(tx, place.folder, place.message)?;
    let missing = entry.copies.max(1).saturating_sub(left);

    // L'origine est en cours de remoisson, après une renumérotation : la ligne est peut-être en mémoire
    // chez celui qui moissonne, et la source incomplète. Rien ne se conclut de ce qu'on ne voit pas. Le
    // geste est retenu comme annulé, et la même demande aura sa vraie réponse à la fin.
    let remade: bool = tx
        .prepare_cached("SELECT uidnext IS NULL AND synced_at IS NULL FROM folders WHERE id = ?1")?
        .query_row(params![place.folder.0], |row| row.get(0))?;
    if remade && (rows.is_empty() || missing > 0) {
        // Écrit à **chaque** demande, même répétée : la ligne en mémoire ne se voit pas d'ici, et rien ne
        // dit que la marque actuelle est venue après sa lecture. Se taire laisserait repartir le message.
        keep_from_filters(tx, place)?;
        remember(&mut undone.remaking, origin.account);
        if left == 0 {
            undone.unseen.push(place);
        } else {
            undone.busy.push(place);
        }
        return Ok(());
    }
    let known = match target {
        Some(target) if missing > 0 => copies_at(tx, target, place.message)?,
        _ => 0,
    };
    if missing == 0 || known == 0 {
        if left == 0 {
            // Le geste est fini, et la cible n'a pas encore été relue.
            remember(&mut undone.accounts, origin.account);
            undone.unseen.push(place);
            return Ok(());
        }
        // Un message à plusieurs copies, dont une est partie sans qu'on la voie encore.
        copy_may_exist |= missing > 0;
        keep_from_filters(tx, place)?;
        undone.restored.push(place);
        if copy_may_exist {
            undone.copy_may_exist.push(place);
        }
        return Ok(());
    }
    let Some(target) = target else {
        return Ok(());
    };

    // 3. Le geste est fini : le déplacement inverse — sauf s'il est déjà demandé, ou si le message
    // est reparti de la cible vers ailleurs.
    let back = rows_at(tx, target, place.message)?;
    let homeward = |row: &Move| folders.resolve(origin.account, &row.target) == Some(place.folder);
    if back.iter().any(|it| !homeward(it)) {
        undone.superseded.push(place);
        return Ok(());
    }
    if let Some(refused) = back.iter().find(|it| it.state == MoveState::Refused) {
        // Le fournisseur a refusé ce retour. Le redemander d'office tournerait en rond.
        undone.refused.push(FileRefusal {
            message: place.message,
            folder: Some(target),
            code: RefusalCode::Server,
            reason: refused
                .last_error
                .clone()
                .unwrap_or_else(|| RefusalCode::Server.sentence().to_owned()),
        });
        return Ok(());
    }
    if !back.is_empty() {
        undone.returning.push(place);
        return Ok(());
    }
    if folders.is_gmail_all(place.folder) {
        undone.refused.push(refuse(RefusalCode::GmailArchive));
        return Ok(());
    }
    let mut plan = plan_moves(
        tx,
        &MoveRequest {
            account: origin.account,
            from: Some(target),
            messages: &[place.message],
            to: Destination::Folder(place.folder),
            filter: None,
        },
    )?;
    // Pas plus que ce qui était parti : la cible en avait peut-être déjà une. Les plus récentes
    // d'abord ; les octets sont les mêmes.
    plan.staged
        .sort_unstable_by_key(|it| std::cmp::Reverse(it.uid));
    plan.staged
        .truncate(usize::try_from(missing).unwrap_or(usize::MAX));
    let plan = stage(tx, plan, now, None)?;
    if plan.staged.is_empty() {
        undone.refused.extend(
            plan.refused
                .into_iter()
                .map(|it| translated(it.message, target, it.reason)),
        );
        return Ok(());
    }
    remember(&mut undone.accounts, origin.account);
    undone.returning.push(place);
    Ok(())
}

/// Un message rendu à une boîte de réception y reste : aucun filtre ne le prendra pour une arrivée.
fn keep_from_filters(tx: &Transaction<'_>, place: Place) -> Result<()> {
    tx.prepare_cached(UNDONE)?
        .execute(params![place.message.0, place.folder.0])?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "filing_tests.rs"]
mod tests;
