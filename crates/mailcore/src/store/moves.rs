//! Déplacer un message côté serveur : le geste, la file d'intentions, et ce que la poussée en lit.
//!
//! ## Ce que ce module fait, et ce qu'il ne fait pas
//!
//! Aucun réseau. Un geste écrit une ligne de `moves` (`SCHEMA_V19`) et rend la main — la règle 3
//! du `CLAUDE.md`. La poussée est faite par la moisson, qui a la connexion : voir
//! `mailsync::moves`. C'est la forme de `\Seen` (`store::flags`), appliquée à un déplacement, et
//! la conception est écrite dans `docs/design-deplacement.md`.
//!
//! **Jamais une suppression définitive.** « Supprimer » est un déplacement vers la corbeille ;
//! rien ici ne sait vider un dossier, et la poussée n'émet jamais `EXPUNGE` ni `CLOSE`.
//!
//! ## Une ligne par copie
//!
//! La leçon de `flag_pushes` : le serveur connaît des UID dans des boîtes. Un geste sur un message
//! dans un dossier vise toutes ses copies **de ce dossier**, et rien ailleurs.
//!
//! ## Les états
//!
//! | état | ce qui est sûr | qui peut y toucher |
//! |---|---|---|
//! | `pending` | rien n'est parti | geste (recible, annule), poussée (prend) |
//! | `moving` | `UID MOVE` peut-être parti | poussée seule |
//! | `copying` | `UID COPY` peut-être parti | poussée seule |
//! | `copied` | le serveur a dit avoir copié ; la source reste à purger | poussée ; geste (annule) tant qu'aucune copie n'est désignée |
//! | `refused` | refusé **avant toute écriture** chez le serveur | geste (recible, annule, relance) |
//!
//! Une ligne réussie disparaît, dans la transaction qui oublie la copie source.
//!
//! **`copied` se revérifie avant la purge.** Entre deux passages, un autre client peut supprimer
//! la copie de la cible, ou le dossier qui la portait. La poussée demande donc au serveur si la
//! copie est encore là avant de purger la source ; absente, elle retire de la source le
//! `\Deleted` qu'elle y avait posé, puis rend la ligne à `pending` ([`Store::release_copied`]).
//! C'est la seule sortie de `copied` qui recopie, et aucun geste n'y mène.
//!
//! **« Absente » demande une réponse décisive** — depuis le 2026-12-04 : l'UID de la copie, sous
//! la validité que la cible annonce, et il n'y est plus. Une copie qu'aucun UID ne désigne — le
//! serveur n'a pas dit `COPYUID` — et qu'aucune recherche ne retrouve n'est pas absente, elle est
//! **inconnue** : la ligne attend, sans purge ni nouvelle copie ([`Store::hold_unknown_copies`]),
//! et c'est la seule ligne prise qu'un geste peut retirer ([`Store::cancel_move`]). La recopier
//! faisait un doublon de plus à chaque passage chez un serveur dont la taille annoncée ment.
//!
//! **`copied_uid` dit quelle copie est connue**, et c'est sur lui que l'annulation se décide :
//! [`Store::confirm_copies`] l'écrit **avant** que la purge ne pose `\Deleted`, donc une ligne
//! sans UID de copie ne porte jamais notre marque, et l'oublier ne laisse rien à défaire chez le
//! serveur.
//!
//! ## Le sens de l'erreur
//!
//! Chaque passage à `moving` ou `copying` est écrit et validé **durablement** avant la commande
//! qu'il décrit : une coupure peut laisser un faux « peut-être parti », jamais un faux « rien
//! n'est parti ». À la différence de SMTP, IMAP permet de demander : la poussée tranche un état
//! incertain en interrogeant le serveur, pas l'utilisateur.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::error::{Error, Result};
use crate::model::{AccountId, FolderId, FolderKind, MessageFlags, MessageId, RemoteCopy};
use crate::store::Store;
use crate::store::filters::{FilterId, emptied_by_the_provider};

/// L'identifiant d'une ligne de `moves`, tel que `mail move --pending` l'affiche.
///
/// `AUTOINCREMENT` : un numéro ne désigne qu'une ligne, pour toujours — la leçon de `SCHEMA_V16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MoveId(pub i64);

/// L'état d'une ligne. Voir le module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoveState {
    /// Rien n'est parti.
    Pending,
    /// `UID MOVE` peut-être parti.
    Moving,
    /// `UID COPY` peut-être parti.
    Copying,
    /// Le serveur a dit avoir copié ; la source reste à purger, après vérification. La copie est
    /// **connue** quand [`Move::copied`] la désigne, **inconnue** sinon.
    Copied,
    /// Refusé avant toute écriture chez le serveur.
    Refused,
}

impl MoveState {
    /// L'étiquette rangée dans `moves.state`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Moving => "moving",
            Self::Copying => "copying",
            Self::Copied => "copied",
            Self::Refused => "refused",
        }
    }

    /// Relit une étiquette.
    ///
    /// # Errors
    ///
    /// [`Error::CorruptRow`] sur une valeur inconnue : un état qu'on ne connaît pas ne doit pas
    /// être deviné, ni dans un sens ni dans l'autre.
    pub fn parse(label: &str) -> Result<Self> {
        Ok(match label {
            "pending" => Self::Pending,
            "moving" => Self::Moving,
            "copying" => Self::Copying,
            "copied" => Self::Copied,
            "refused" => Self::Refused,
            _ => {
                return Err(Error::CorruptRow {
                    what: "moves.state",
                });
            }
        })
    }

    /// Vrai pour une ligne **prise** par une poussée : aucun geste ne la touche plus.
    #[must_use]
    pub const fn in_progress(self) -> bool {
        matches!(self, Self::Moving | Self::Copying | Self::Copied)
    }
}

/// Où va le message.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MoveTarget {
    /// Un dossier connu du store.
    Folder(FolderId),
    /// Un chemin à créer chez le serveur s'il n'y est pas (`--create`), séparé par `/` comme
    /// `folders.path`. **Même quand le store le connaît** : voir [`Destination::Create`].
    Create(String),
}

/// Le témoin d'un `copying` : l'état de la cible juste avant le `UID COPY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Witness {
    /// `UIDVALIDITY` de la cible.
    pub uidvalidity: u32,
    /// `UIDNEXT` de la cible : une copie faite par nous a un UID au moins égal.
    pub uidnext: u32,
}

/// Ce que `COPYUID` a dit de la copie faite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopiedAs {
    /// L'UID de la copie dans la cible.
    pub uid: u32,
    /// La validité sous laquelle cet UID vaut.
    pub uidvalidity: u32,
}

/// Une ligne de `moves`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Move {
    /// Son numéro.
    pub id: MoveId,
    /// Le dossier source.
    pub folder: FolderId,
    /// L'UID de la copie à déplacer.
    pub uid: u32,
    /// La validité sous laquelle cet UID a été lu.
    pub uidvalidity: u32,
    /// Le message que l'UID désigne.
    pub message: MessageId,
    /// La cible.
    pub target: MoveTarget,
    /// L'état.
    pub state: MoveState,
    /// **Pas avant** cette heure, en secondes Unix : celle du geste, ou celle du geste plus son
    /// délai d'annulation. Voir [`Move::held`].
    pub asked_at: i64,
    /// La dernière tentative — ou, quand la même erreur se répète, depuis quand elle dure :
    /// [`Store::note_move_errors`] ne réécrit pas une phrase identique.
    pub tried_at: Option<i64>,
    /// La phrase du dernier refus ou de la dernière erreur, composée après la décision.
    pub last_error: Option<String>,
    /// Le témoin de `copying`.
    pub witness: Option<Witness>,
    /// La copie faite, en `copied` : ce que `COPYUID` en a dit, ou celle qu'une vérification a
    /// retrouvée avec les mêmes octets. `None` : aucune copie n'est désignée.
    pub copied: Option<CopiedAs>,
    /// Le filtre qui a demandé, `None` pour un geste.
    pub filter: Option<FilterId>,
}

impl Move {
    /// Vrai si la ligne est **retenue** : rien n'est parti, et le délai d'annulation court encore.
    /// La poussée ne la voit pas ; la liste, elle, l'a déjà quittée.
    ///
    /// La même règle que [`DUE`], pour qui tient déjà la ligne ; un test vérifie qu'elles sont
    /// d'accord, seconde par seconde.
    #[must_use]
    pub const fn held(&self, now: i64) -> bool {
        matches!(self.state, MoveState::Pending)
            && now < self.asked_at
            && self.asked_at <= now.saturating_add(HOLD_BOUND)
    }

    /// Vrai si [`Store::cancel_move`] retirera cette ligne. **La même règle que son `WHERE`**,
    /// dite ici pour un client qui doit savoir quel geste proposer sans connaître la machine
    /// d'états ; un test vérifie qu'elles sont d'accord, état par état.
    #[must_use]
    pub const fn cancellable(&self) -> bool {
        match self.state {
            MoveState::Pending | MoveState::Refused => true,
            MoveState::Copied => self.copied.is_none(),
            MoveState::Moving | MoveState::Copying => false,
        }
    }
}

/// Ce que l'utilisateur désigne comme cible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// Un dossier du compte.
    Folder(FolderId),
    /// La corbeille du compte : le dossier de rôle `trash`, et un seul.
    Trash,
    /// Un chemin à créer s'il n'existe pas **chez le serveur**. Il reste un chemin jusqu'à la
    /// poussée, qui a le `LIST` du passage : le store garde des dossiers que le serveur
    /// n'annonce plus.
    Create(String),
}

/// Une demande de déplacement.
#[derive(Debug, Clone)]
pub struct MoveRequest<'a> {
    /// Le compte : source et cible doivent en être.
    pub account: AccountId,
    /// Le dossier source, quand l'utilisateur l'a nommé.
    pub from: Option<FolderId>,
    /// Les messages, tels que `mail search` les rend.
    pub messages: &'a [MessageId],
    /// La cible.
    pub to: Destination,
    /// Le filtre qui demande, `None` pour un geste : ses refus se lisent sur le filtre
    /// (`moves.filter_id`, `SCHEMA_V20`). Un geste qui remplace une ligne d'un filtre la reprend
    /// à son compte, et l'inverse.
    pub filter: Option<crate::store::filters::FilterId>,
}

/// Une ligne que le geste écrit, ou écrirait sous `--dry-run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    /// Le dossier source.
    pub folder: FolderId,
    /// L'UID de la copie.
    pub uid: u32,
    /// Le message.
    pub message: MessageId,
    /// La cible.
    pub target: MoveTarget,
}

/// Un message que le geste refuse, avec sa raison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// Le message.
    pub message: MessageId,
    /// La phrase.
    pub reason: String,
}

/// Le résultat d'un geste : ce qui est mis en file, ce qui est refusé.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MovePlan {
    /// Les lignes écrites — ou qui le seraient, sous `--dry-run`.
    pub staged: Vec<Planned>,
    /// Les messages refusés.
    pub refused: Vec<Refusal>,
}

/// Une intention relue **par message** avant une renumérotation du dossier source.
///
/// Pendant la remoisson elle ne vit qu'en mémoire, où une annulation ne peut pas la supprimer. `kept` est
/// le compte des gestes de garde du message ([`KEEP_IN_INBOX`]) à la lecture : s'il a changé quand on la
/// repose, l'utilisateur a annulé entre-temps, et elle ne revient pas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    message: MessageId,
    target: MoveTarget,
    state: MoveState,
    asked_at: i64,
    tried_at: Option<i64>,
    last_error: Option<String>,
    witness: Option<Witness>,
    copied: Option<CopiedAs>,
    filter: Option<FilterId>,
    kept: i64,
}

impl Carried {
    /// Le message que l'intention désigne.
    #[must_use]
    pub const fn message(&self) -> MessageId {
        self.message
    }
}

/// Le droit de pousser les déplacements d'un store : **un seul pousseur à la fois**.
///
/// Deux `UID COPY` du même message feraient deux copies. La coquille, le démon et `mail move`
/// peuvent ouvrir le même store ; le premier qui prend ce verrou pousse, les autres sautent leur
/// passage — ils ne l'attendent pas, le travail est en train d'être fait. Un fichier à côté de la
/// base pour la raison de `DeliveryLock` : sous Windows un verrou de fichier est obligatoire, et
/// verrouiller la base empêcherait de la lire.
#[derive(Debug)]
pub struct MovesLock {
    _file: std::fs::File,
}

/// Le plus loin qu'une ligne peut être retenue, en secondes. Au-delà, l'heure écrite est celle
/// d'une horloge qui a reculé depuis : la ligne part, elle ne reste pas en file pour toujours.
const HOLD_BOUND: i64 = 60;

/// Une ligne que la poussée peut regarder à l'heure `?2` : tout, sauf une ligne `pending` dont le
/// délai d'annulation court encore. **L'inverse de [`Move::held`]**, `60` étant [`HOLD_BOUND`].
///
/// Le délai est porté par la ligne, pas par qui met la synchronisation en file : une moisson déjà
/// en file, ou lancée par un autre processus, ne pousse pas trop tôt. La forme de
/// `outbox.retry_after`.
const DUE: &str = "NOT (state = 'pending' AND asked_at > ?2 AND asked_at <= ?2 + 60)";

/// L'utilisateur garde le message `?1` dans le dossier `?2`, si c'est une boîte de réception.
///
/// `messages.filtered` vaut 0 — jamais examiné —, 1 — examiné —, et **au-delà, un compte** de ces
/// gestes. Tout ce qui n'est pas 0 veut dire « examiné », comme avant. Le compte sert à voir un geste
/// fait puis annulé pendant qu'un filtre lisait la boîte : il ne laisse aucune ligne dans `moves`.
pub(super) const KEEP_IN_INBOX: &str = "
    UPDATE messages SET filtered = max(filtered, 1) + 1
     WHERE id = ?1 AND EXISTS (SELECT 1 FROM folders WHERE id = ?2 AND kind = 'inbox')";

/// L'utilisateur annule un geste sur le message `?1` dans le dossier `?2`. Comme [`KEEP_IN_INBOX`], et
/// aussi dans tout dossier **en cours de remoisson** : la ligne à supprimer est peut-être en mémoire
/// chez celui qui moissonne, et ce compte est ce qui l'empêchera de la reposer — voir [`Carried`].
pub(super) const UNDONE: &str = "
    UPDATE messages SET filtered = max(filtered, 1) + 1
     WHERE id = ?1 AND EXISTS (SELECT 1 FROM folders WHERE id = ?2
                                AND (kind = 'inbox' OR uidnext IS NULL AND synced_at IS NULL))";

/// Les copies d'un message dans un dossier, avec l'état de leur ligne.
///
/// **L'index est nommé.** Laissé libre, SQLite prend la clé primaire pour servir l'`ORDER BY`, et lit
/// le dossier entier à **chaque** message : une milliseconde par message sur une boîte de trente
/// mille, une seconde sous le verrou pour un lot de mille (`cargo xtask measure-gestures`).
pub(super) const COPIES_IN_FOLDER: &str = "
    SELECT u.uid, m.state, u.flags FROM remote_uids u INDEXED BY remote_uids_message
      LEFT JOIN moves m ON m.folder_id = u.folder_id AND m.uid = u.uid
     WHERE u.folder_id = ?1 AND u.message_id = ?2
     ORDER BY u.uid";

/// Le fichier du verrou de poussée, à la racine du store.
const MOVES_LOCK: &str = "moves.lock";

pub(super) const COLUMNS: &str =
    "id, folder_id, uid, uidvalidity, message_id, target_id, target_path, state,
     asked_at, tried_at, last_error, target_validity_before, target_uidnext_before, copied_uid,
     copied_validity, filter_id";

/// Lit une ligne de `moves` dans l'ordre de [`COLUMNS`].
pub(super) fn row_of(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Move, String)> {
    let target = match (
        row.get::<_, Option<i64>>(5)?,
        row.get::<_, Option<String>>(6)?,
    ) {
        (Some(id), _) => MoveTarget::Folder(FolderId(id)),
        (None, Some(path)) => MoveTarget::Create(path),
        // La contrainte `CHECK` l'interdit ; une base abîmée retombe sur un chemin vide, que la
        // poussée ne sait pas créer — la ligne reste en attente, visible, plutôt que de partir.
        (None, None) => MoveTarget::Create(String::new()),
    };
    let witness = match (
        row.get::<_, Option<u32>>(11)?,
        row.get::<_, Option<u32>>(12)?,
    ) {
        (Some(uidvalidity), Some(uidnext)) => Some(Witness {
            uidvalidity,
            uidnext,
        }),
        _ => None,
    };
    let copied = match (
        row.get::<_, Option<u32>>(13)?,
        row.get::<_, Option<u32>>(14)?,
    ) {
        (Some(uid), Some(uidvalidity)) => Some(CopiedAs { uid, uidvalidity }),
        _ => None,
    };
    let state: String = row.get(7)?;
    Ok((
        Move {
            id: MoveId(row.get(0)?),
            folder: FolderId(row.get(1)?),
            uid: row.get(2)?,
            uidvalidity: row.get(3)?,
            message: MessageId(row.get(4)?),
            target,
            // Remplacé par l'appelant, qui sait rendre l'erreur : voir `collect_moves`.
            state: MoveState::Pending,
            asked_at: row.get(8)?,
            tried_at: row.get(9)?,
            last_error: row.get(10)?,
            witness,
            copied,
            filter: row.get::<_, Option<i64>>(15)?.map(FilterId),
        },
        state,
    ))
}

/// Les deux colonnes de la cible, pour un `WHERE … IS ?` ou un `INSERT`.
pub(super) fn target_columns(target: &MoveTarget) -> (Option<i64>, Option<&str>) {
    match target {
        MoveTarget::Folder(id) => (Some(id.0), None),
        MoveTarget::Create(path) => (None, Some(path.as_str())),
    }
}

impl Store {
    /// Le geste : met en file le déplacement des messages demandés, ou dit sans rien écrire ce
    /// qui serait mis en file (`dry_run`).
    ///
    /// ## Une fonction pour les deux
    ///
    /// `--dry-run` appelle **la même** planification, sans l'écriture : la liste affichée est celle
    /// que l'écriture aurait produite, pas une seconde lecture qui pourrait en différer. Sous
    /// `dry_run`, la transaction n'est jamais validée et aucune instruction d'écriture n'est émise.
    ///
    /// ## Le refus d'une ligne prise est dans le `WHERE`
    ///
    /// Une ligne en `moving`, `copying` ou `copied` appartient à la poussée. Le dernier geste
    /// remplace le précédent sur une ligne `pending` ou `refused` — comme pour `\Seen` —, et sur une
    /// ligne prise l'`UPSERT` ne fait rien : ce n'est pas un `if` après lecture, qui laisserait une
    /// fenêtre entre la lecture et l'écriture.
    ///
    /// # Errors
    ///
    /// [`Error::MoveRefused`] quand la demande entière est impossible — cible hors du compte,
    /// corbeille absente ou ambiguë —, [`Error::Sqlite`] sinon.
    pub fn request_moves(
        &self,
        request: &MoveRequest<'_>,
        now: i64,
        dry_run: bool,
    ) -> Result<MovePlan> {
        if dry_run {
            // Une transaction de lecture, abandonnée sans écriture : rien n'a été émis, et le
            // `ROLLBACK` ne touche à rien. Elle marche sur un store ouvert en lecture
            // (`Store::open_reader`), qui est ce que `mail move --dry-run` ouvre.
            let tx = self.connection().unchecked_transaction()?;
            return plan_moves(&tx, request);
        }
        let tx = self.immediate_moves()?;
        Self::write_moves(tx, request, now)
    }

    /// Demande le déplacement d'**arrivées**, pour un filtre : comme [`Self::request_moves`], sans
    /// les messages examinés depuis que la passe a lu la boîte.
    ///
    /// Un geste annulé pendant ce temps ne laisse aucune ligne pour l'arrêter : seul reste le
    /// drapeau que l'annulation a posé, et il se relit ici, dans la transaction qui écrit. Un
    /// filtre appliqué **à la main** ne passe pas par là : il vise aussi ce qui a été examiné.
    ///
    /// # Errors
    ///
    /// Celles de [`Self::request_moves`].
    pub fn request_arrival_moves(&self, request: &MoveRequest<'_>, now: i64) -> Result<MovePlan> {
        self.request_still(request, now, |_, mark| mark == 0)
    }

    /// Demande les déplacements d'un filtre appliqué **à la main** : comme [`Self::request_moves`],
    /// sans les messages que l'utilisateur a gardés depuis que `kept` a été lu
    /// ([`Self::kept_marks`]).
    ///
    /// # Errors
    ///
    /// Celles de [`Self::request_moves`].
    pub fn request_applied_moves(
        &self,
        request: &MoveRequest<'_>,
        now: i64,
        kept: &HashMap<MessageId, i64>,
    ) -> Result<MovePlan> {
        self.request_still(request, now, |message, mark| {
            mark <= 1 || kept.get(&message) == Some(&mark)
        })
    }

    /// Les messages que l'utilisateur a gardés dans une boîte de réception — un geste annulé, ou un
    /// geste vers elle —, avec leur marque, qui change à chaque fois ([`KEEP_IN_INBOX`]).
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn kept_marks(&self) -> Result<HashMap<MessageId, i64>> {
        let mut statement = self
            .connection()
            .prepare_cached("SELECT id, filtered FROM messages WHERE filtered > 1")?;
        let rows = statement.query_map([], |row| Ok((MessageId(row.get(0)?), row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// La demande, réduite aux messages dont la marque convient encore dans la transaction qui écrit.
    fn request_still(
        &self,
        request: &MoveRequest<'_>,
        now: i64,
        wanted: impl Fn(MessageId, i64) -> bool,
    ) -> Result<MovePlan> {
        let tx = self.immediate_moves()?;
        let mut messages = Vec::with_capacity(request.messages.len());
        {
            let mut marks = tx.prepare_cached("SELECT filtered FROM messages WHERE id = ?1")?;
            for &message in request.messages {
                let mark: Option<i64> = marks
                    .query_row(params![message.0], |row| row.get(0))
                    .optional()?;
                if mark.is_some_and(|mark| wanted(message, mark)) {
                    messages.push(message);
                }
            }
        }
        let request = MoveRequest {
            messages: &messages,
            ..request.clone()
        };
        Self::write_moves(tx, &request, now)
    }

    fn immediate_moves(&self) -> Result<rusqlite::Transaction<'_>> {
        // **Immédiate** : la planification lit, puis l'écriture écrit. Une transaction différée
        // échouerait en `SQLITE_BUSY` au passage de la lecture à l'écriture si un autre processus
        // validait entre les deux — la coquille et `mail move` sur le même store.
        Ok(rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?)
    }

    /// Planifie, écrit et valide : la fin commune des deux demandes.
    fn write_moves(
        tx: rusqlite::Transaction<'_>,
        request: &MoveRequest<'_>,
        now: i64,
    ) -> Result<MovePlan> {
        let plan = plan_moves(&tx, request)?;
        let plan = stage(&tx, plan, now, request.filter)?;
        tx.commit()?;
        if !plan.staged.is_empty() {
            tracing::info!(
                lignes = plan.staged.len(),
                refus = plan.refused.len(),
                "déplacements mis en file"
            );
        }
        Ok(plan)
    }
}

/// Retire une ligne que [`Store::cancel_move`] peut retirer, et garde le message dans sa boîte de
/// réception : un filtre qui l'avait lu avant ne doit pas l'emporter.
pub(super) fn cancel_row(tx: &rusqlite::Connection, id: MoveId) -> Result<Option<MoveState>> {
    let row: Option<(String, i64, i64)> = tx
        .query_row(
            "DELETE FROM moves
              WHERE id = ?1
                AND (state IN ('pending', 'refused')
                     OR (state = 'copied' AND copied_uid IS NULL))
          RETURNING state, message_id, folder_id",
            params![id.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((state, message, folder)) = row else {
        return Ok(None);
    };
    tx.prepare_cached(UNDONE)?
        .execute(params![message, folder])?;
    MoveState::parse(&state).map(Some)
}

/// Le compte des gestes de garde d'un message. « Jamais examiné » et « examiné » y sont pareils : une
/// passe de filtres n'est pas une annulation.
fn kept(conn: &rusqlite::Connection, message: MessageId) -> Result<i64> {
    Ok(conn
        .prepare_cached("SELECT max(filtered, 1) FROM messages WHERE id = ?1")?
        .query_row(params![message.0], |row| row.get(0))?)
}

/// L'écriture du geste : chaque ligne planifiée est écrite ou **remplace** la précédente, sauf si
/// la poussée l'a prise, ou si un **filtre** remplacerait un geste — les deux refus sont dans le
/// `WHERE` de l'`UPSERT`.
///
/// Séparée de [`plan_moves`] pour qu'un test puisse prendre une ligne **entre** les deux : sous la
/// transaction immédiate de [`Store::request_moves`], c'est impossible, et la planification refuse
/// déjà une ligne prise. Ce `WHERE` est la seconde barrière, et sans ce découpage aucun test ne
/// pourrait tomber s'il manquait.
pub(super) fn stage(
    tx: &rusqlite::Connection,
    mut plan: MovePlan,
    now: i64,
    filter: Option<crate::store::filters::FilterId>,
) -> Result<MovePlan> {
    let mut kept = Vec::with_capacity(plan.staged.len());
    let mut raced: Vec<MessageId> = Vec::new();
    {
        let mut upsert = tx.prepare_cached(
            "INSERT INTO moves (folder_id, uid, uidvalidity, message_id, target_id,
                                    target_path, state, asked_at, filter_id)
                 SELECT ?1, ?2, uidvalidity, ?3, ?4, ?5, 'pending', ?6, ?7
                   FROM folders WHERE id = ?1 AND uidvalidity IS NOT NULL
                 ON CONFLICT (folder_id, uid) DO UPDATE SET
                     uidvalidity = excluded.uidvalidity,
                     filter_id   = excluded.filter_id,
                     message_id  = excluded.message_id,
                     target_id   = excluded.target_id,
                     target_path = excluded.target_path,
                     state       = 'pending',
                     asked_at    = excluded.asked_at,
                     tried_at    = NULL,
                     last_error  = NULL,
                     target_validity_before = NULL,
                     target_uidnext_before  = NULL,
                     copied_uid      = NULL,
                     copied_validity = NULL
                  WHERE moves.state IN ('pending', 'refused')
                    AND (excluded.filter_id IS NULL OR moves.filter_id IS NOT NULL)",
        )?;
        // Un geste vers la boîte de réception veut dire « garde-le là » : le message reçoit le
        // drapeau des filtres, sinon sa copie neuve — un UID au-dessus du repère — serait prise
        // pour une arrivée et rangée aussitôt ailleurs. Un filtre, lui, ne vise jamais la boîte
        // de réception (`save_filter` le refuse).
        let mut keep_in_inbox = tx.prepare_cached(KEEP_IN_INBOX)?;
        for row in plan.staged.drain(..) {
            let (target_id, target_path) = target_columns(&row.target);
            let changed = upsert.execute(params![
                row.folder.0,
                row.uid,
                row.message.0,
                target_id,
                target_path,
                now,
                filter.map(|it| it.0)
            ])?;
            if changed == 0 && filter.is_some() {
                // **Le geste de l'utilisateur gagne** : la ligne est la sienne, écrite depuis que le
                // filtre a lu la boîte — ou la poussée vient de prendre celle d'un filtre. Le
                // message part déjà, et le dire comme un refus ferait chercher une panne.
                continue;
            }
            if changed == 0 {
                // Prise entre la planification et l'écriture : la poussée l'a.
                if !raced.contains(&row.message) {
                    raced.push(row.message);
                }
            } else {
                if let (None, Some(target)) = (filter, target_id) {
                    keep_in_inbox.execute(params![row.message.0, target])?;
                }
                kept.push(row);
            }
        }
    }
    // Un message dont une copie a été refusée ne part qu'à moitié : ses autres lignes restent
    // en file, la phrase dit laquelle ne l'est pas.
    for message in raced {
        plan.refused.push(Refusal {
            message,
            reason: IN_PROGRESS.to_owned(),
        });
    }
    plan.staged = kept;
    Ok(plan)
}

impl Store {
    /// Les intentions d'un dossier source que la poussée doit regarder à l'heure `now` : tout sauf
    /// `refused` et les lignes retenues ([`Move::held`]), par numéro croissant.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn moves_in(&self, folder: FolderId, now: i64) -> Result<Vec<Move>> {
        let mut statement = self.connection().prepare_cached(&format!(
            "SELECT {COLUMNS} FROM moves
              WHERE folder_id = ?1 AND state <> 'refused' AND {DUE} ORDER BY id"
        ))?;
        let rows = statement.query_map(params![folder.0, now], row_of)?;
        collect_moves(rows)
    }

    /// Toutes les lignes, tous états, pour `mail move --pending` et `moves.list`.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn all_moves(&self) -> Result<Vec<Move>> {
        let mut statement = self
            .connection()
            .prepare_cached(&format!("SELECT {COLUMNS} FROM moves ORDER BY id"))?;
        let rows = statement.query_map([], row_of)?;
        collect_moves(rows)
    }

    /// Une ligne par son numéro.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn move_by_id(&self, id: MoveId) -> Result<Option<Move>> {
        let mut statement = self
            .connection()
            .prepare_cached(&format!("SELECT {COLUMNS} FROM moves WHERE id = ?1"))?;
        let rows = statement.query_map(params![id.0], row_of)?;
        Ok(collect_moves(rows)?.into_iter().next())
    }

    /// Vrai si le dossier a une intention que la poussée doit regarder à l'heure `now`.
    ///
    /// C'est la question de `mailsync::sync::up_to_date` : avec `\Seen`, la seule raison
    /// **locale** de ne pas sauter un dossier.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn has_moves(&self, folder: FolderId, now: i64) -> Result<bool> {
        Ok(self
            .connection()
            .prepare_cached(&format!(
                "SELECT EXISTS (SELECT 1 FROM moves
                                 WHERE folder_id = ?1 AND state <> 'refused' AND {DUE})"
            ))?
            .query_row(params![folder.0, now], |row| row.get(0))?)
    }

    /// Le nombre de lignes de la file, refusées comprises. Pour `mail doctor`.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn moves_count(&self) -> Result<(u64, u64)> {
        Ok(self.connection().query_row(
            "SELECT count(*), coalesce(sum(state = 'refused'), 0) FROM moves",
            [],
            |row| {
                let all: i64 = row.get(0)?;
                let refused: i64 = row.get(1)?;
                Ok((all.unsigned_abs(), refused.unsigned_abs()))
            },
        )?)
    }

    /// Prend le verrou de poussée, **sans attendre** : `None` si un autre pousseur le tient.
    ///
    /// Voir [`MovesLock`]. Ne pas l'attendre est un choix : l'autre pousseur fait le travail, et
    /// une moisson qui attendrait la fin de sa poussée retarderait l'arrivée du courrier pour un
    /// geste qui sera fait de toute façon.
    ///
    /// # Errors
    ///
    /// [`Error::Io`] si le fichier ne s'ouvre ou ne se verrouille pas, [`Error::ReadOnly`] pour
    /// un store ouvert en lecture.
    pub fn lock_moves(&self) -> Result<Option<MovesLock>> {
        let path = self.root().join(MOVES_LOCK);
        self.refuse_if_reader(&path)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.as_std_path())
            .map_err(|source| Error::Io {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Some(MovesLock { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(source)) => Err(Error::Io { path, source }),
        }
    }

    /// Prend des lignes pour les pousser : `to`, **pour celles qui sont encore telles qu'elles ont
    /// été lues** — état, cible **et** heure. Rend les lignes prises, dans leur nouvel état.
    ///
    /// L'état seul ne suffit pas : une ligne **reciblée** entre la lecture et la prise reste
    /// `pending`, et partirait vers l'ancienne cible. Une ligne qui a bougé n'est pas prise ; la
    /// condition est dans le `WHERE`, pour la raison de `Store::claim_outgoing`. L'heure compte
    /// aussi : une ligne redemandée vers la même cible est de nouveau retenue, et la prendre
    /// ferait partir un geste que l'utilisateur peut encore annuler.
    ///
    /// Écrit **durablement**, et en **une** transaction pour le lot : c'est la transition qu'une
    /// coupure ne doit pas défaire, puisqu'elle précède la commande qu'elle décrit — et une par
    /// ligne coûterait un `fsync` et un réveil de chaque client par message, sur un dossier de dix
    /// mille.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn claim_moves(
        &self,
        seen: &[Move],
        to: MoveState,
        witness: Option<Witness>,
        now: i64,
    ) -> Result<Vec<Move>> {
        if seen.is_empty() {
            return Ok(Vec::new());
        }
        self.durably(|conn| {
            let mut statement = conn.prepare_cached(
                "UPDATE moves SET state = ?5, tried_at = ?6,
                        target_validity_before = coalesce(?7, target_validity_before),
                        target_uidnext_before  = coalesce(?8, target_uidnext_before)
                  WHERE id = ?1 AND state = ?2 AND target_id IS ?3 AND target_path IS ?4
                    AND asked_at = ?9",
            )?;
            let mut taken = Vec::with_capacity(seen.len());
            for row in seen {
                let (target_id, target_path) = target_columns(&row.target);
                let changed = statement.execute(params![
                    row.id.0,
                    row.state.as_str(),
                    target_id,
                    target_path,
                    to.as_str(),
                    now,
                    witness.map(|it| it.uidvalidity),
                    witness.map(|it| it.uidnext),
                    row.asked_at,
                ])?;
                if changed == 1 {
                    let mut claimed = row.clone();
                    claimed.state = to;
                    claimed.tried_at = Some(now);
                    if witness.is_some() {
                        claimed.witness = witness;
                    }
                    taken.push(claimed);
                }
            }
            Ok(taken)
        })
    }

    /// Des copies existent dans la cible : `copying` → `copied`, avec ce que `COPYUID` en a dit
    /// pour chacune.
    ///
    /// Durable, en une transaction : après elle, plus de `COPY` pour ces lignes — sauf si le
    /// serveur dit la copie disparue de la cible, voir [`Store::release_copied`].
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn mark_copied(&self, done: &[(MoveId, Option<CopiedAs>)], now: i64) -> Result<usize> {
        if done.is_empty() {
            return Ok(0);
        }
        self.durably(|conn| {
            let mut statement = conn.prepare_cached(
                "UPDATE moves SET state = 'copied', tried_at = ?2, copied_uid = ?3,
                        copied_validity = ?4
                  WHERE id = ?1 AND state = 'copying'",
            )?;
            let mut marked = 0;
            for (id, copied) in done {
                marked += statement.execute(params![
                    id.0,
                    now,
                    copied.map(|it| it.uid),
                    copied.map(|it| it.uidvalidity)
                ])?;
            }
            Ok(marked)
        })
    }

    /// Refuse des lignes, **avant toute écriture chez le serveur**, avec leur phrase — chacune
    /// **dans l'état où elle a été lue**, cible comprise.
    ///
    /// ## Jamais depuis `copied`
    ///
    /// Une ligne `copied` a une copie dans la cible : la refuser permettrait `--retry`, donc
    /// `refused` → `pending` → un second `COPY` — le doublon que tout le reste existe pour
    /// empêcher. Le `WHERE` l'exclut ; un refus après la copie passe par
    /// [`Store::note_move_errors`], qui garde l'état.
    ///
    /// Une ligne `moving` ou `copying` ne se refuse que sur la **réponse** `NO` ou `BAD` à sa
    /// propre commande, et c'est à l'appelant de le savoir : un `UID COPY` refusé rend la cible
    /// dans son état d'avant (RFC 3501 §6.4.7), et un `UID MOVE` refusé laisse chaque message
    /// déplacé **ou** intact (RFC 6851 §3.3) — l'appelant redemande la présence et ne refuse que
    /// les UID encore là. Rien n'a donc été écrit chez le serveur pour une ligne refusée. Sur
    /// une coupure, en revanche, on ne sait pas : la ligne garde son état, et le passage suivant
    /// demande.
    ///
    /// Rend le nombre de lignes refusées.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn refuse_moves(&self, seen: &[Move], reason: &str, now: i64) -> Result<usize> {
        if seen.is_empty() {
            return Ok(0);
        }
        let tx = self.connection().unchecked_transaction()?;
        let mut refused = 0;
        {
            let mut statement = tx.prepare_cached(
                "UPDATE moves SET state = 'refused', last_error = ?4, tried_at = ?5
                  WHERE id = ?1 AND state = ?6 AND state <> 'copied'
                    AND target_id IS ?2 AND target_path IS ?3",
            )?;
            for row in seen {
                let (target_id, target_path) = target_columns(&row.target);
                refused += statement.execute(params![
                    row.id.0,
                    target_id,
                    target_path,
                    reason,
                    now,
                    row.state.as_str()
                ])?;
            }
        }
        tx.commit()?;
        Ok(refused)
    }

    /// Range une erreur sur des lignes **sans changer leur état** : un refus après la copie, ou
    /// une poussée qui n'a pas pu aller au bout.
    ///
    /// ## La même phrase ne se réécrit pas
    ///
    /// Une purge que le serveur refuse durablement revient à chaque passage, avec la même phrase.
    /// La réécrire — `tried_at` compris — ferait une validation par passage pour ne rien
    /// apprendre, donc un réveil de chaque client qui attend le store : la leçon de
    /// `refresh_ref_flags`, une ligne identique ne s'écrit pas. `tried_at` dit donc depuis quand
    /// **cette** erreur dure.
    ///
    /// Rend le nombre de lignes **dans l'état lu**, écrites ou non : c'est ce que la poussée
    /// compte comme « en attente », et une phrase répétée n'en attend pas moins.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn note_move_errors(&self, seen: &[Move], reason: &str, now: i64) -> Result<usize> {
        if seen.is_empty() {
            return Ok(0);
        }
        let tx = self.connection().unchecked_transaction()?;
        let mut noted = 0;
        {
            let mut write = tx.prepare_cached(
                "UPDATE moves SET last_error = ?2, tried_at = ?3
                  WHERE id = ?1 AND state = ?4 AND last_error IS NOT ?2",
            )?;
            let mut held = tx.prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM moves WHERE id = ?1 AND state = ?2)",
            )?;
            for row in seen {
                let state = row.state.as_str();
                if write.execute(params![row.id.0, reason, now, state])? == 1
                    || held.query_row(params![row.id.0, state], |it| it.get::<_, bool>(0))?
                {
                    noted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(noted)
    }

    /// La copie d'une ligne `copied` **n'est plus dans la cible** : la ligne repart de `pending`.
    ///
    /// ## La seule sortie de `copied` qui ne termine pas
    ///
    /// `copied` disait « une copie existe dans la cible », et la purge suivait sans redemander.
    /// Or entre deux passages — une purge refusée, une coupure — un autre client peut supprimer
    /// cette copie, ou le dossier qui la portait : purger alors effaçait le message du serveur. La
    /// poussée revérifie donc la copie avant de purger, et n'appelle cette fonction que sur une
    /// **réponse du serveur** qui dit l'absence — jamais sur un refus, une coupure ou une réponse
    /// illisible —, et **après** avoir retiré de la source le `\Deleted` qu'elle y avait posé.
    /// L'état du serveur est alors celui d'avant le geste : `pending` le dit, et le passage
    /// copie de nouveau. Aucun geste n'y mène — `--retry` refuse toujours une ligne `copied`, et
    /// `--cancel` l'oublie sans la recopier.
    ///
    /// ## Une réponse **décisive**
    ///
    /// L'UID de la copie, sous la validité que la cible annonce, et il n'y est plus ; ou la cible
    /// elle-même partie. Une recherche par contenu qui ne trouve rien ne l'est pas : la taille
    /// qu'un serveur annonce peut mentir, et la copie être là. Une telle ligne attend
    /// ([`Store::hold_unknown_copies`]) — la recopier faisait un doublon par passage.
    ///
    /// Durable, et seulement pour une ligne encore telle qu'elle a été lue, copie comprise.
    ///
    /// Rend le nombre de lignes rendues à `pending`.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn release_copied(&self, seen: &[Move], reason: &str, now: i64) -> Result<usize> {
        if seen.is_empty() {
            return Ok(0);
        }
        self.durably(|conn| {
            let mut statement = conn.prepare_cached(
                "UPDATE moves SET state = 'pending', last_error = ?2, tried_at = ?3,
                        target_validity_before = NULL, target_uidnext_before = NULL,
                        copied_uid = NULL, copied_validity = NULL
                  WHERE id = ?1 AND state = 'copied'
                    AND copied_uid IS ?4 AND copied_validity IS ?5
                    AND target_id IS ?6 AND target_path IS ?7",
            )?;
            let mut released = 0;
            for row in seen {
                let (target_id, target_path) = target_columns(&row.target);
                released += statement.execute(params![
                    row.id.0,
                    reason,
                    now,
                    row.copied.map(|it| it.uid),
                    row.copied.map(|it| it.uidvalidity),
                    target_id,
                    target_path,
                ])?;
            }
            Ok(released)
        })
    }

    /// Des copies retrouvées dans la cible pour des lignes `copied` — par leur contenu, faute d'un
    /// UID sûr : chacune reçoit l'UID de sa copie, **avant** toute purge.
    ///
    /// ## Avant la purge, et dans le `WHERE`
    ///
    /// Une ligne `copied` sans UID de copie s'annule ([`Store::cancel_move`]) ; avec, non. Écrire
    /// l'UID avant de poser `\Deleted` sur la source tranche la course entre la poussée et une
    /// annulation : la première des deux écritures gagne, la seconde ne trouve plus la ligne telle
    /// qu'elle l'a lue. Une ligne annulée n'est donc jamais purgée, et une ligne qu'on purge ne
    /// s'annule plus — c'est ce qui garantit qu'une ligne sans UID de copie ne porte jamais notre
    /// marque. Et l'UID retenu rend décisive la vérification suivante, par son numéro.
    ///
    /// Seulement des copies **aux mêmes octets** que le message : l'UID retenu désigne alors ce
    /// message-là, et la fin de la purge peut l'enregistrer dans la cible
    /// ([`Store::finish_moves`]).
    ///
    /// Durable. Rend les lignes confirmées, dans leur nouvel état ; celles qui ont bougé — une
    /// annulation passée avant — n'y sont pas.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn confirm_copies(&self, found: &[(Move, CopiedAs)], now: i64) -> Result<Vec<Move>> {
        if found.is_empty() {
            return Ok(Vec::new());
        }
        self.durably(|conn| {
            let mut statement = conn.prepare_cached(
                "UPDATE moves SET copied_uid = ?2, copied_validity = ?3, tried_at = ?4,
                        last_error = NULL
                  WHERE id = ?1 AND state = 'copied'
                    AND copied_uid IS ?5 AND copied_validity IS ?6
                    AND target_id IS ?7 AND target_path IS ?8",
            )?;
            let mut confirmed = Vec::with_capacity(found.len());
            for (row, copy) in found {
                let (target_id, target_path) = target_columns(&row.target);
                let changed = statement.execute(params![
                    row.id.0,
                    copy.uid,
                    copy.uidvalidity,
                    now,
                    row.copied.map(|it| it.uid),
                    row.copied.map(|it| it.uidvalidity),
                    target_id,
                    target_path,
                ])?;
                if changed == 1 && row.state == MoveState::Copied {
                    let mut it = row.clone();
                    it.copied = Some(*copy);
                    it.tried_at = Some(now);
                    it.last_error = None;
                    confirmed.push(it);
                }
            }
            Ok(confirmed)
        })
    }

    /// Des lignes `copied` dont la copie n'a pu être **ni trouvée ni dite absente** : elles
    /// attendent, sans purge ni nouvelle copie, leur phrase rangée — et sans UID de copie.
    ///
    /// ## Pourquoi pas `pending`
    ///
    /// Une recherche qui ne trouve rien n'est pas une absence. Le serveur qui n'a pas dit
    /// `COPYUID` et dont la taille annoncée ment a la copie, et ne la montre pas : rendre la ligne
    /// à `pending` la recopiait, un doublon de plus dans la cible à chaque passage, sans que la
    /// source soit jamais purgée. Une copie qui ne peut pas être établie n'est jamais refaite sans
    /// l'utilisateur : la ligne attend, la recherche recommence au passage suivant, et
    /// [`Store::cancel_move`] la retire.
    ///
    /// ## Pourquoi l'UID part
    ///
    /// Il n'arrive ici que sous une validité que la cible n'a plus — il ne désigne plus rien — ou
    /// d'une cible qui n'en annonce aucune. Le garder ferait croire la copie connue, et refuser
    /// l'annulation d'une ligne qui attendrait alors pour toujours. **L'appelant retire d'abord
    /// de la source la marque `\Deleted`** : une ligne sans UID de copie n'en porte jamais de
    /// nôtre, et c'est ce qui rend son annulation sûre sans parler au serveur.
    ///
    /// La même phrase ne se réécrit pas, comme pour [`Store::note_move_errors`]. Rend le nombre de
    /// lignes encore `copied`.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn hold_unknown_copies(&self, seen: &[Move], reason: &str, now: i64) -> Result<usize> {
        if seen.is_empty() {
            return Ok(0);
        }
        let tx = self.connection().unchecked_transaction()?;
        let mut held = 0;
        {
            let mut write = tx.prepare_cached(
                "UPDATE moves SET last_error = ?2, tried_at = ?3,
                        copied_uid = NULL, copied_validity = NULL
                  WHERE id = ?1 AND state = 'copied'
                    AND copied_uid IS ?4 AND copied_validity IS ?5
                    AND (copied_uid IS NOT NULL OR last_error IS NOT ?2)",
            )?;
            let mut still = tx.prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM moves WHERE id = ?1 AND state = 'copied')",
            )?;
            for row in seen {
                if write.execute(params![
                    row.id.0,
                    reason,
                    now,
                    row.copied.map(|it| it.uid),
                    row.copied.map(|it| it.uidvalidity),
                ])? == 1
                    || still.query_row(params![row.id.0], |it| it.get::<_, bool>(0))?
                {
                    held += 1;
                }
            }
        }
        tx.commit()?;
        Ok(held)
    }

    /// Une cible à créer existe maintenant : les lignes `pending` vers ce chemin pointent le
    /// dossier. **Relire les lignes après** : celles qu'on tenait en main ont changé de cible, et
    /// [`Store::claim_moves`] ne prend qu'une ligne telle qu'elle a été lue.
    ///
    /// Si ce chemin était la boîte de réception, les messages reçoivent le drapeau des filtres,
    /// comme à l'écriture d'un geste vers un dossier connu : la cible ne se savait qu'ici.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn retarget_created(
        &self,
        folder: FolderId,
        path: &str,
        created: FolderId,
    ) -> Result<usize> {
        let tx = self.connection().unchecked_transaction()?;
        tx.execute(
            "UPDATE messages SET filtered = max(filtered, 1) + 1
              WHERE EXISTS (SELECT 1 FROM folders WHERE id = ?3 AND kind = 'inbox')
                AND id IN (SELECT message_id FROM moves
                            WHERE folder_id = ?1 AND state = 'pending' AND target_path = ?2
                              AND filter_id IS NULL)",
            params![folder.0, path, created.0],
        )?;
        let changed = tx.execute(
            "UPDATE moves SET target_id = ?3, target_path = NULL
              WHERE folder_id = ?1 AND state = 'pending' AND target_path = ?2",
            params![folder.0, path, created.0],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// Termine des déplacements : la source n'a plus ces copies.
    ///
    /// Dans **une** transaction : chaque copie source est oubliée — la référence part avec la
    /// dernière — et sa ligne avec elle ([`crate::Writer::forget_copy`] le fait). Et quand
    /// `COPYUID` a dit où est la copie **et** que la validité qu'il annonce est celle que le store
    /// a de la cible, la copie de la cible est enregistrée tout de suite, avec les drapeaux de la
    /// source : sans ça, vider un dossier de dix mille messages vers la corbeille retéléchargerait
    /// les dix mille corps à la moisson suivante de la corbeille.
    ///
    /// **Seulement si le store ne la connaît pas déjà**, et **sans `\Deleted`** : une moisson de
    /// la cible faite entre la copie et la fin de la purge a enregistré ses vrais drapeaux, et la
    /// marque de purge de la source n'en est pas un.
    ///
    /// Rend le nombre de lignes terminées.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn finish_moves(
        &self,
        folder: FolderId,
        done: &[Move],
        copied: &HashMap<u32, CopiedAs>,
    ) -> Result<usize> {
        if done.is_empty() {
            return Ok(0);
        }
        let writer = self.writer()?;
        let mut finished = 0;
        let mut targets: Vec<FolderId> = Vec::new();
        for row in done {
            let tx = writer.transaction();
            let source: Option<(u32, i64)> = tx
                .prepare_cached(
                    "SELECT u.flags, m.date FROM remote_uids u
                       JOIN messages m ON m.id = u.message_id
                      WHERE u.folder_id = ?1 AND u.uid = ?2",
                )?
                .query_row(params![folder.0, row.uid], |it| {
                    Ok((it.get(0)?, it.get(1)?))
                })
                .optional()?;

            if let (Some(copy), MoveTarget::Folder(target), Some((flags, date))) =
                (copied.get(&row.uid), &row.target, source)
            {
                let known: Option<u32> = tx
                    .prepare_cached("SELECT uidvalidity FROM folders WHERE id = ?1")?
                    .query_row(params![target.0], |it| it.get(0))
                    .optional()?
                    .flatten();
                // **Seulement une copie que le store ne connaît pas encore.** Une moisson de la
                // cible a pu l'enregistrer avant la fin de la purge — une purge refusée, une
                // coupure entre la copie et la purge — avec les drapeaux **du serveur** : un autre
                // client l'a peut-être lue depuis. L'écraser avec ceux de la source la montrait non
                // lue pour toujours, puisque sous `CONDSTORE` rien ne la fait relire. Et un
                // `COPYUID` faux qui désignerait la copie d'un autre message ne l'attribue pas.
                let recorded: bool = tx
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM remote_uids
                                         WHERE folder_id = ?1 AND uid = ?2)",
                    )?
                    .query_row(params![target.0, copy.uid], |it| it.get(0))?;
                if known == Some(copy.uidvalidity) && !recorded {
                    // **Jamais `\Deleted`** : c'est la marque de purge de la source — la nôtre,
                    // relue par une moisson —, pas un drapeau de la copie.
                    let flags =
                        MessageFlags::from_bits_truncate(flags).difference(MessageFlags::DELETED);
                    writer.record_copy(&RemoteCopy {
                        folder: *target,
                        uid: copy.uid,
                        message: row.message,
                        flags,
                        modseq: None,
                    })?;
                    writer.insert_ref(row.message, *target, date, flags)?;
                    // **Une marque pas encore poussée suit la copie.** Un clic tombé après la
                    // poussée des marques de ce passage n'est connu que sous l'UID source, qui
                    // disparaît : sans ça, le serveur ne l'apprendrait jamais.
                    tx.prepare_cached(
                        "INSERT INTO flag_pushes (folder_id, uid, marked_at, seen)
                         SELECT ?3, ?4, marked_at, seen FROM flag_pushes
                          WHERE folder_id = ?1 AND uid = ?2
                         ON CONFLICT (folder_id, uid) DO NOTHING",
                    )?
                    .execute(params![folder.0, row.uid, target.0, copy.uid])?;
                    if !targets.contains(target) {
                        targets.push(*target);
                    }
                }
            }

            if let Some(message) = writer.forget_copy(folder, row.uid)? {
                writer.remove_ref(message, folder)?;
            }
            writer
                .transaction()
                .prepare_cached("DELETE FROM flag_pushes WHERE folder_id = ?1 AND uid = ?2")?
                .execute(params![folder.0, row.uid])?;
            // `forget_copy` a retiré la ligne ; celle-ci couvre la ligne dont la copie n'était
            // déjà plus connue du store — une moisson l'avait vue partir.
            writer
                .transaction()
                .prepare_cached("DELETE FROM moves WHERE id = ?1")?
                .execute(params![row.id.0])?;
            finished += 1;
        }
        for target in targets {
            writer.refresh_ref_flags(target)?;
        }
        writer.commit()?;
        Ok(finished)
    }

    /// Annule une ligne **pas commencée** — `pending` ou `refused` —, ou une ligne `copied` dont
    /// **aucune copie n'est désignée**. Le refus est dans le `WHERE`.
    ///
    /// ## La ligne `copied` sans copie connue
    ///
    /// Le serveur a dit avoir copié sans dire où (`COPYUID`), et la poussée n'a retrouvé aucune
    /// copie aux mêmes octets : elle attend sans purger ni recopier
    /// ([`Store::hold_unknown_copies`]). Sans ce geste, elle attendrait pour toujours, le message
    /// masqué de la source. L'oublier le rend à la source, et **il n'y a rien à défaire chez le
    /// serveur** : une telle ligne ne porte jamais notre `\Deleted` — la purge ne part qu'après
    /// [`Store::confirm_copies`], qui lui donne un UID, et une ligne dont l'UID ne vaut plus n'en
    /// perd l'UID qu'une fois la marque retirée. Une copie peut rester dans la cible : l'appelant
    /// le dit.
    ///
    /// Les autres lignes prises restent refusées : `moving` et `copying` ont peut-être une
    /// commande en vol, et une ligne `copied` dont la copie est connue reprend à la purge à chaque
    /// passage — l'oublier laisserait la copie dans la cible **et** le message dans la source,
    /// purgé ou non selon que la marque était posée.
    ///
    /// [`Move::cancellable`] dit la même règle, pour un client.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn cancel_move(&self, id: MoveId) -> Result<bool> {
        Ok(self.cancel_move_saying(id)?.is_some())
    }

    /// [`Store::cancel_move`], qui rend l'état de la ligne retirée — `None` si rien ne l'a été.
    ///
    /// L'état est celui que **la suppression elle-même** a vu (`RETURNING`), pas une lecture
    /// d'avant : entre les deux, la poussée peut avoir pris une ligne `pending` et l'avoir copiée.
    /// Un client qui doit dire « une copie peut rester dans la cible » le dit d'après ceci.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn cancel_move_saying(&self, id: MoveId) -> Result<Option<MoveState>> {
        let tx = self.immediate_moves()?;
        let state = cancel_row(&tx, id)?;
        tx.commit()?;
        Ok(state)
    }

    /// Relance une ligne refusée : `refused` → `pending`. Seulement depuis `refused`, qui ne
    /// s'atteint qu'avant toute écriture — une relance ne peut donc pas recopier.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn retry_move(&self, id: MoveId, now: i64) -> Result<bool> {
        let changed = self.connection().execute(
            "UPDATE moves SET state = 'pending', last_error = NULL, asked_at = ?2, tried_at = NULL
              WHERE id = ?1 AND state = 'refused'",
            params![id.0, now],
        )?;
        Ok(changed == 1)
    }

    /// Les intentions d'un dossier, **par message**, avant une renumérotation.
    ///
    /// Les UID ne valent plus rien, mais tant que `remote_uids` porte l'ancienne numérotation, on
    /// sait quel message chacun désignait. À lire **avant** `Writer::forget_copies`, qui efface les
    /// lignes avec les copies. Une intention par message : ses copies du dossier partaient
    /// ensemble.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`], [`Error::CorruptRow`].
    pub fn pending_moves_by_message(&self, folder: FolderId) -> Result<Vec<Carried>> {
        let mut carried: Vec<Carried> = Vec::new();
        for row in self
            .all_moves()?
            .into_iter()
            .filter(|it| it.folder == folder)
        {
            if carried.iter().any(|it| it.message == row.message) {
                continue;
            }
            carried.push(Carried {
                message: row.message,
                target: row.target,
                state: row.state,
                asked_at: row.asked_at,
                tried_at: row.tried_at,
                last_error: row.last_error,
                witness: row.witness,
                copied: row.copied,
                filter: row.filter,
                kept: kept(self.connection(), row.message)?,
            });
        }
        Ok(carried)
    }

    /// Repose sur la nouvelle numérotation les intentions relues avant elle.
    ///
    /// **En gardant l'état et les témoins** — ce que le geste ne sait pas faire, puisqu'il refuse
    /// une ligne prise et remet une ligne libre à `pending`. Une ligne `copied` reste `copied` : son
    /// `copied_uid` désigne une copie de la **cible**, que la renumérotation de la source n'a pas
    /// touchée. Une ligne `moving` ou `copying` aussi : la poussée suivante demandera au serveur.
    ///
    /// Une intention **annulée pendant la remoisson** ne revient pas — sauf si la poussée l'avait
    /// commencée : le serveur a peut-être déjà copié, et seule la poussée suivante peut le lui demander.
    ///
    /// Un message qui n'est pas revenu dans la source perd son geste, journalisé : il n'y a plus
    /// rien à déplacer. Le message qui a hérité de l'ancien UID n'est jamais touché.
    ///
    /// Rend le nombre de lignes reposées.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn reattach_moves(&self, folder: FolderId, carried: &[Carried]) -> Result<usize> {
        if carried.is_empty() {
            return Ok(0);
        }
        // **Immédiate**, comme dans [`Store::request_moves`] : elle lit avant d'écrire, et un refus
        // ici perd les gestes, qui ne vivent plus qu'en mémoire.
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection(),
            TransactionBehavior::Immediate,
        )?;
        let mut placed = 0;
        let mut lost = 0;
        let mut undone = 0;
        {
            let mut uids = tx.prepare_cached(
                "SELECT u.uid, f.uidvalidity FROM remote_uids u
                   JOIN folders f ON f.id = u.folder_id
                  WHERE u.folder_id = ?1 AND u.message_id = ?2 AND f.uidvalidity IS NOT NULL",
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO moves (folder_id, uid, uidvalidity, message_id, target_id,
                                    target_path, state, asked_at, tried_at, last_error,
                                    target_validity_before, target_uidnext_before, copied_uid,
                                    copied_validity, filter_id)
                 -- Le filtre a pu être supprimé pendant la moisson : la ligne reste, sans lui.
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                         (SELECT id FROM filters WHERE id = ?15))
                 ON CONFLICT (folder_id, uid) DO NOTHING",
            )?;
            for intent in carried {
                let free = match intent.state {
                    MoveState::Pending | MoveState::Refused => true,
                    MoveState::Copied => intent.copied.is_none(),
                    _ => false,
                };
                if free && kept(&tx, intent.message)? != intent.kept {
                    undone += 1;
                    continue;
                }
                let found: Vec<(u32, u32)> = uids
                    .query_map(params![folder.0, intent.message.0], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                if found.is_empty() {
                    lost += 1;
                    continue;
                }
                let (target_id, target_path) = target_columns(&intent.target);
                for (uid, validity) in found {
                    placed += insert.execute(params![
                        folder.0,
                        uid,
                        validity,
                        intent.message.0,
                        target_id,
                        target_path,
                        intent.state.as_str(),
                        intent.asked_at,
                        intent.tried_at,
                        intent.last_error,
                        intent.witness.map(|it| it.uidvalidity),
                        intent.witness.map(|it| it.uidnext),
                        intent.copied.map(|it| it.uid),
                        intent.copied.map(|it| it.uidvalidity),
                        intent.filter.map(|it| it.0),
                    ])?;
                }
            }
        }
        tx.commit()?;
        if undone > 0 {
            tracing::info!(
                folder = folder.0,
                lignes = undone,
                "déplacements annulés pendant la remoisson"
            );
        }
        if lost > 0 {
            tracing::warn!(
                folder = folder.0,
                perdus = lost,
                "déplacements sans objet : le message n'est pas revenu après la renumérotation"
            );
        }
        if placed > 0 {
            tracing::info!(
                folder = folder.0,
                lignes = placed,
                "déplacements reposés sur la nouvelle numérotation"
            );
        }
        Ok(placed)
    }

    /// Les messages qui ont une copie côté serveur dans un dossier : ce que `mail move --all`
    /// déplace.
    ///
    /// # Errors
    ///
    /// [`Error::Sqlite`].
    pub fn messages_with_copies(&self, folder: FolderId) -> Result<Vec<MessageId>> {
        let mut statement = self.connection().prepare_cached(
            "SELECT DISTINCT message_id FROM remote_uids WHERE folder_id = ?1 ORDER BY message_id",
        )?;
        let rows = statement.query_map(params![folder.0], |row| Ok(MessageId(row.get(0)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

/// La phrase d'une ligne déjà prise par une poussée.
pub(super) const IN_PROGRESS: &str =
    "déplacement en cours : la poussée a déjà commencé, attendez qu'elle se termine";

/// La phrase d'un message qu'un autre client a marqué supprimé sans le purger. La poussée a la
/// sienne, qui dit en plus que rien n'a été touché.
pub const MARKED_DELETED: &str = "ce message est marqué supprimé par un autre client, sans être \
     purgé : le déplacer emporterait la marque, et la cible le perdrait à la première purge. \
     Retirez la marque dans ce client d'abord";

/// Relit l'état de chaque ligne, en refusant une valeur inconnue.
pub(super) fn collect_moves(
    rows: impl Iterator<Item = rusqlite::Result<(Move, String)>>,
) -> Result<Vec<Move>> {
    let mut out = Vec::new();
    for row in rows {
        let (mut found, state) = row?;
        found.state = MoveState::parse(&state)?;
        out.push(found);
    }
    Ok(out)
}

/// Un message à plusieurs endroits, et un geste qui ne dit pas d'où le prendre. Aucune de ces phrases
/// ne cite d'option de commande : elles vont autant à un écran qu'à un terminal.
pub const SEVERAL_SOURCES: &str = "le message est dans plusieurs dossiers du compte : choisissez \
     celui d'où le déplacer";

/// Aucun dossier que le compte annonce comme corbeille.
pub const NO_TRASH: &str =
    "ce compte n'a pas de corbeille reconnue : choisissez le dossier où déplacer le message";

/// Plusieurs dossiers pourraient être la corbeille : mailcore n'en choisit pas un.
pub const SEVERAL_TRASHES: &str = "ce compte a plusieurs dossiers qui ressemblent à une corbeille : \
     choisissez celui qui convient";

/// La planification, **en lecture seule** : commune au geste et à `--dry-run`.
pub(super) fn plan_moves(
    conn: &rusqlite::Connection,
    request: &MoveRequest<'_>,
) -> Result<MovePlan> {
    let target = resolve_destination(conn, request.account, &request.to)?;
    // **Un filtre ne supprime jamais.** Sa cible a été vérifiée quand il a été écrit ; le rôle du
    // dossier est relu à chaque découverte, et a pu changer depuis.
    if let (Some(_), MoveTarget::Folder(folder)) = (request.filter, &target) {
        let kind: String = conn.query_row(
            "SELECT kind FROM folders WHERE id = ?1",
            params![folder.0],
            |row| row.get(0),
        )?;
        if let Some(reason) = emptied_by_the_provider(FolderKind::from_str_lossy(&kind)) {
            return Err(Error::MoveRefused {
                reason: reason.to_owned(),
            });
        }
    }
    if let Some(from) = request.from {
        let account: Option<i64> = conn
            .query_row(
                "SELECT account_id FROM folders WHERE id = ?1",
                params![from.0],
                |row| row.get(0),
            )
            .optional()?;
        if account != Some(request.account.0) {
            return Err(Error::MoveRefused {
                reason: "le dossier source n'est pas dans ce compte".to_owned(),
            });
        }
    }

    let mut plan = MovePlan::default();
    let mut sources = conn.prepare_cached(
        "SELECT DISTINCT u.folder_id, f.uidvalidity FROM remote_uids u
           JOIN folders f ON f.id = u.folder_id
          WHERE u.message_id = ?1 AND f.account_id = ?2
          ORDER BY u.folder_id",
    )?;
    let mut uids = conn.prepare_cached(COPIES_IN_FOLDER)?;
    let mut path_of = conn.prepare_cached("SELECT path FROM folders WHERE id = ?1")?;

    for &message in request.messages {
        let refuse = |plan: &mut MovePlan, reason: &str| {
            plan.refused.push(Refusal {
                message,
                reason: reason.to_owned(),
            });
        };
        let found: Vec<(FolderId, Option<u32>)> = sources
            .query_map(params![message.0, request.account.0], |row| {
                Ok((FolderId(row.get(0)?), row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let found: Vec<(FolderId, Option<u32>)> = match request.from {
            Some(from) => found.into_iter().filter(|it| it.0 == from).collect(),
            None => found,
        };
        let (folder, validity) = match found.as_slice() {
            [] if request.from.is_some() => {
                refuse(
                    &mut plan,
                    "aucune copie côté serveur dans ce dossier : rien à déplacer",
                );
                continue;
            }
            [] => {
                refuse(
                    &mut plan,
                    "aucune copie côté serveur dans ce compte : un message importé d'un mbox ne \
                     se déplace pas",
                );
                continue;
            }
            [one] => *one,
            _ => {
                refuse(&mut plan, SEVERAL_SOURCES);
                continue;
            }
        };
        let same = match &target {
            MoveTarget::Folder(id) => *id == folder,
            // Un chemin à créer qui est celui de la source : la poussée le trouverait dans le
            // `LIST`, et déplacerait le message dans son propre dossier.
            MoveTarget::Create(path) => path_of
                .query_row(params![folder.0], |row| row.get::<_, String>(0))
                .optional()?
                .is_some_and(|it| it == *path),
        };
        if same {
            refuse(
                &mut plan,
                "la cible est le dossier source : rien à déplacer",
            );
            continue;
        }
        if validity.is_none() {
            refuse(
                &mut plan,
                "dossier jamais synchronisé : sans UIDVALIDITY, aucun UID n'est sûr",
            );
            continue;
        }
        let copies: Vec<(u32, Option<String>, u32)> = uids
            .query_map(params![folder.0, message.0], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let busy = copies.iter().any(|(_, state, _)| {
            state
                .as_deref()
                .and_then(|it| MoveState::parse(it).ok())
                .is_some_and(MoveState::in_progress)
        });
        if busy {
            refuse(&mut plan, IN_PROGRESS);
            continue;
        }
        // **Un message qu'un autre client a marqué supprimé ne part pas avec sa marque.** `MOVE`
        // et `COPY` gardent les drapeaux : la copie arriverait `\Deleted` dans la cible, et la
        // première purge de n'importe quel client l'y effacerait — le courrier que l'utilisateur
        // vient de ranger. Ce que le store sait ici peut dater : la poussée revérifie chez le
        // serveur, et c'est elle qui fait foi.
        if copies.iter().any(|(_, _, flags)| {
            MessageFlags::from_bits_truncate(*flags).contains(MessageFlags::DELETED)
        }) {
            refuse(&mut plan, MARKED_DELETED);
            continue;
        }
        for (uid, _, _) in copies {
            plan.staged.push(Planned {
                folder,
                uid,
                message,
                target: target.clone(),
            });
        }
    }
    Ok(plan)
}

/// La cible d'une demande, vérifiée : du compte, et sans ambiguïté.
fn resolve_destination(
    conn: &rusqlite::Connection,
    account: AccountId,
    to: &Destination,
) -> Result<MoveTarget> {
    match to {
        Destination::Folder(folder) => {
            let owner: Option<i64> = conn
                .query_row(
                    "SELECT account_id FROM folders WHERE id = ?1",
                    params![folder.0],
                    |row| row.get(0),
                )
                .optional()?;
            if owner != Some(account.0) {
                return Err(Error::MoveRefused {
                    reason: "la cible n'est pas un dossier de ce compte : un déplacement entre \
                             deux comptes n'existe pas"
                        .to_owned(),
                });
            }
            Ok(MoveTarget::Folder(*folder))
        }
        Destination::Trash => {
            let mut statement = conn.prepare_cached(
                "SELECT id FROM folders WHERE account_id = ?1 AND kind = ?2 ORDER BY id",
            )?;
            let found: Vec<i64> = statement
                .query_map(params![account.0, FolderKind::Trash.as_str()], |row| {
                    row.get(0)
                })?
                .collect::<rusqlite::Result<_>>()?;
            match found.as_slice() {
                [one] => Ok(MoveTarget::Folder(FolderId(*one))),
                [] => Err(Error::MoveRefused {
                    reason: NO_TRASH.to_owned(),
                }),
                _ => Err(Error::MoveRefused {
                    reason: SEVERAL_TRASHES.to_owned(),
                }),
            }
        }
        // **`--create` reste une intention, même quand le store connaît le chemin.** Le store
        // garde les dossiers que le serveur n'annonce plus — la découverte n'en retire aucun —,
        // et le résoudre ici en dossier connu faisait refuser la ligne à la poussée, « relancez
        // avec --create », sur une commande qui le portait déjà : une boucle sans sortie. C'est la
        // poussée, qui a le `LIST` du passage, qui sait si le dossier existe chez le serveur.
        Destination::Create(path) => {
            let path = path.trim_matches('/');
            if path.is_empty() {
                return Err(Error::MoveRefused {
                    reason: "un dossier à créer doit avoir un nom".to_owned(),
                });
            }
            if path.split('/').any(str::is_empty) {
                return Err(Error::MoveRefused {
                    reason: "un dossier à créer ne peut pas avoir de niveau vide (« // »)"
                        .to_owned(),
                });
            }
            Ok(MoveTarget::Create(path.to_owned()))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::model::{BlobHash, SyncState};
    use crate::store::write::NewMessage;

    /// Un compte IMAP : `INBOX` (validité 1000), `Trash` (rôle corbeille, validité 2000),
    /// `Archives` ; trois messages dans `INBOX`, aux UID 1 à 3, et un message importé d'un mbox,
    /// sans copie côté serveur.
    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        account: AccountId,
        inbox: FolderId,
        trash: FolderId,
        archives: FolderId,
        messages: Vec<MessageId>,
        imported: MessageId,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let store = Store::open(&root).unwrap();
        let writer = store.writer().unwrap();
        let account = writer.upsert_account("imap", "compte").unwrap();
        let inbox = writer
            .upsert_folder(account, "INBOX", FolderKind::Inbox)
            .unwrap();
        let trash = writer
            .upsert_folder(account, "Trash", FolderKind::Trash)
            .unwrap();
        let archives = writer
            .upsert_folder(account, "Archives", FolderKind::Other)
            .unwrap();
        for (folder, validity) in [(inbox, 1_000), (trash, 2_000), (archives, 3_000)] {
            writer
                .set_sync_state(
                    folder,
                    &SyncState {
                        remote_name: b"x".to_vec(),
                        uidvalidity: Some(validity),
                        ..SyncState::default()
                    },
                )
                .unwrap();
        }
        let mut messages = Vec::new();
        for uid in 1..=4_u32 {
            let body = format!("message {uid}");
            let (message, _) = writer
                .insert_message(&NewMessage {
                    blob: BlobHash::of(body.as_bytes()),
                    rfc822_id: None,
                    date: 1_700_000_000 + i64::from(uid),
                    from_addr: "a@b.c",
                    from_name: None,
                    subject: "sujet",
                    size: 10,
                    has_attachments: false,
                })
                .unwrap();
            writer
                .insert_ref(
                    message,
                    inbox,
                    1_700_000_000 + i64::from(uid),
                    MessageFlags::empty(),
                )
                .unwrap();
            if uid <= 3 {
                writer
                    .record_copy(&RemoteCopy {
                        folder: inbox,
                        uid,
                        message,
                        flags: MessageFlags::empty(),
                        modseq: None,
                    })
                    .unwrap();
                messages.push(message);
            } else {
                messages.push(message);
            }
        }
        writer.commit().unwrap();
        let imported = messages.pop().unwrap();
        Fixture {
            _dir: dir,
            store,
            account,
            inbox,
            trash,
            archives,
            messages,
            imported,
        }
    }

    fn request<'a>(f: &Fixture, messages: &'a [MessageId], to: Destination) -> MoveRequest<'a> {
        MoveRequest {
            account: f.account,
            from: Some(f.inbox),
            messages,
            to,
            filter: None,
        }
    }

    fn shown(f: &Fixture) -> Vec<MessageId> {
        f.store
            .page(f.inbox, None, 100)
            .unwrap()
            .into_iter()
            .map(|it| it.id)
            .collect()
    }

    #[test]
    fn a_gesture_writes_one_pending_row_per_copy_and_hides_the_message() {
        let f = fixture();
        let plan = f
            .store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        assert_eq!(plan.refused, Vec::new());
        assert_eq!(plan.staged.len(), 1);
        assert_eq!(plan.staged[0].target, MoveTarget::Folder(f.trash));

        let rows = f.store.all_moves().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, MoveState::Pending);
        assert_eq!(rows[0].uid, 1);
        assert_eq!(
            rows[0].uidvalidity, 1_000,
            "la validité est écrite avec l'UID"
        );
        assert!(
            !shown(&f).contains(&f.messages[0]),
            "le message est encore listé"
        );
        assert_eq!(shown(&f).len(), 3, "les autres restent");
        // Et la cible ne l'a pas : il n'y entre qu'une fois le serveur d'accord.
        assert!(f.store.page(f.trash, None, 10).unwrap().is_empty());
    }

    #[test]
    fn a_message_with_two_copies_in_the_folder_gets_two_rows_and_is_counted_once() {
        let f = fixture();
        {
            let writer = f.store.writer().unwrap();
            writer
                .record_copy(&RemoteCopy {
                    folder: f.inbox,
                    uid: 7,
                    message: f.messages[0],
                    flags: MessageFlags::empty(),
                    modseq: None,
                })
                .unwrap();
            writer.commit().unwrap();
        }
        let before = f.store.folder_counts().unwrap()[&f.inbox];
        assert_eq!(before, (4, 4));
        let plan = f
            .store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        assert_eq!(plan.staged.len(), 2, "une ligne par copie");

        let after = f.store.folder_counts().unwrap()[&f.inbox];
        assert_eq!(after, (3, 3), "deux lignes, une seule référence soustraite");
        // Les compteurs disent ce que la liste montre : la vue est la seule définition.
        assert_eq!(after.0, shown(&f).len() as u64);
    }

    #[test]
    fn a_refused_row_shows_the_message_again_and_a_cancel_too() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        assert_eq!(shown(&f).len(), 2);
        let rows = f.store.all_moves().unwrap();

        assert_eq!(f.store.refuse_moves(&rows[..1], "non", 11).unwrap(), 1);
        assert!(
            shown(&f).contains(&rows[0].message),
            "un refus ne masque pas"
        );
        assert_eq!(f.store.folder_counts().unwrap()[&f.inbox].0, 3);

        assert!(f.store.cancel_move(rows[1].id).unwrap());
        assert_eq!(shown(&f).len(), 4, "une annulation fait réapparaître");
        assert_eq!(f.store.folder_counts().unwrap()[&f.inbox].0, 4);
    }

    #[test]
    fn the_last_gesture_replaces_the_previous_one() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Folder(f.archives)),
                20,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        assert_eq!(rows.len(), 1, "une seule ligne par copie");
        assert_eq!(rows[0].target, MoveTarget::Folder(f.archives));
        assert_eq!(rows[0].asked_at, 20);
    }

    #[test]
    fn a_gesture_on_a_claimed_row_is_refused_in_the_where() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        let taken = f
            .store
            .claim_moves(&rows, MoveState::Moving, None, 11)
            .unwrap();
        assert_eq!(taken.len(), 1);

        let plan = f
            .store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Folder(f.archives)),
                12,
                false,
            )
            .unwrap();
        assert!(plan.staged.is_empty());
        assert_eq!(plan.refused.len(), 1);
        assert!(plan.refused[0].reason.contains("en cours"), "{plan:?}");
        let row = f.store.move_by_id(rows[0].id).unwrap().unwrap();
        assert_eq!(row.state, MoveState::Moving);
        assert_eq!(
            row.target,
            MoveTarget::Folder(f.trash),
            "la cible n'a pas bougé"
        );
        assert!(
            !f.store.cancel_move(rows[0].id).unwrap(),
            "annuler une ligne prise"
        );
        assert!(!f.store.retry_move(rows[0].id, 13).unwrap());
    }

    /// La seconde barrière : une ligne prise **entre** la planification et l'écriture. La
    /// planification ne l'a pas vue prise ; seul le `WHERE` de l'`UPSERT` la protège.
    #[test]
    fn a_row_claimed_between_planning_and_writing_is_left_to_the_pusher() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let plan = {
            let tx = f.store.connection().unchecked_transaction().unwrap();
            plan_moves(
                &tx,
                &request(&f, &f.messages[..1], Destination::Folder(f.archives)),
            )
            .unwrap()
        };
        assert_eq!(
            plan.staged.len(),
            1,
            "précondition : planifiée avant la prise"
        );
        let rows = f.store.all_moves().unwrap();
        f.store
            .claim_moves(&rows, MoveState::Moving, None, 11)
            .unwrap();

        let staged = stage(f.store.connection(), plan, 12, None).unwrap();
        assert!(staged.staged.is_empty(), "{staged:?}");
        assert!(staged.refused[0].reason.contains("en cours"), "{staged:?}");
        let row = f.store.move_by_id(rows[0].id).unwrap().unwrap();
        assert_eq!(
            row.state,
            MoveState::Moving,
            "la ligne prise a été remise en attente"
        );
        assert_eq!(row.target, MoveTarget::Folder(f.trash));
    }

    #[test]
    fn a_row_retargeted_between_reading_and_claiming_is_not_claimed() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let read = f.store.moves_in(f.inbox, 1_000).unwrap();
        // Le geste arrive entre la lecture et la prise.
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Folder(f.archives)),
                11,
                false,
            )
            .unwrap();
        let taken = f
            .store
            .claim_moves(&read, MoveState::Moving, None, 12)
            .unwrap();
        assert!(taken.is_empty(), "prise vers l'ancienne cible : {taken:?}");
        let row = f.store.move_by_id(read[0].id).unwrap().unwrap();
        assert_eq!(row.state, MoveState::Pending);
        assert_eq!(row.target, MoveTarget::Folder(f.archives));
    }

    /// Le même geste, refait vers la **même** cible : le délai d'annulation repart avec lui.
    #[test]
    fn a_row_asked_again_between_reading_and_claiming_is_not_claimed() {
        let f = fixture();
        let ask = |now| {
            let request = request(&f, &f.messages[..1], Destination::Trash);
            f.store.request_moves(&request, now, false).unwrap();
        };
        ask(10);
        let read = f.store.moves_in(f.inbox, 1_000).unwrap();
        ask(11);
        let claim = |seen: &[Move]| f.store.claim_moves(seen, MoveState::Moving, None, 12);
        assert!(claim(&read).unwrap().is_empty(), "un geste ancien est pris");
        let row = f.store.move_by_id(read[0].id).unwrap().unwrap();
        assert_eq!((row.state, row.asked_at), (MoveState::Pending, 11));
        // Le contrôle : la ligne relue se prend.
        assert_eq!(claim(&[row]).unwrap().len(), 1);
    }

    #[test]
    fn a_copied_row_is_never_refused_so_never_retried_into_a_second_copy() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        let copying = f
            .store
            .claim_moves(
                &rows,
                MoveState::Copying,
                Some(Witness {
                    uidvalidity: 2_000,
                    uidnext: 1,
                }),
                11,
            )
            .unwrap();
        assert_eq!(copying[0].witness.unwrap().uidnext, 1);
        assert_eq!(f.store.mark_copied(&[(rows[0].id, None)], 12).unwrap(), 1);
        let copied = f.store.move_by_id(rows[0].id).unwrap().unwrap();
        assert_eq!(copied.state, MoveState::Copied);

        assert_eq!(
            f.store
                .refuse_moves(std::slice::from_ref(&copied), "non", 13)
                .unwrap(),
            0
        );
        assert!(!f.store.retry_move(copied.id, 14).unwrap());
        assert_eq!(
            f.store
                .note_move_errors(std::slice::from_ref(&copied), "purge refusée", 15)
                .unwrap(),
            1
        );
        let after = f.store.move_by_id(copied.id).unwrap().unwrap();
        assert_eq!(after.state, MoveState::Copied, "l'état est gardé");
        assert_eq!(after.last_error.as_deref(), Some("purge refusée"));
        assert!(
            !shown(&f).contains(&copied.message),
            "et le message reste masqué"
        );
    }

    #[test]
    fn a_refused_row_can_be_retried_and_a_cancel_number_is_never_reused() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let first = f.store.all_moves().unwrap()[0].clone();
        f.store
            .refuse_moves(std::slice::from_ref(&first), "non", 11)
            .unwrap();
        assert!(f.store.retry_move(first.id, 12).unwrap());
        assert_eq!(
            f.store.move_by_id(first.id).unwrap().unwrap().state,
            MoveState::Pending
        );
        assert!(f.store.cancel_move(first.id).unwrap());
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                13,
                false,
            )
            .unwrap();
        let second = f.store.all_moves().unwrap()[0].clone();
        assert!(
            second.id > first.id,
            "AUTOINCREMENT : {second:?} après {first:?}"
        );
        assert!(
            !f.store.cancel_move(first.id).unwrap(),
            "l'ancien numéro ne désigne rien"
        );
    }

    #[test]
    fn what_cannot_be_moved_is_refused_with_its_reason() {
        let f = fixture();
        // Importé d'un mbox : aucune copie côté serveur.
        let plan = f
            .store
            .request_moves(
                &MoveRequest {
                    from: None,
                    ..request(&f, &[f.imported], Destination::Trash)
                },
                10,
                false,
            )
            .unwrap();
        assert!(plan.staged.is_empty());
        assert!(plan.refused[0].reason.contains("mbox"), "{plan:?}");

        // Source égale à la cible.
        let plan = f
            .store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Folder(f.inbox)),
                10,
                false,
            )
            .unwrap();
        assert!(plan.refused[0].reason.contains("source"), "{plan:?}");

        // Plusieurs dossiers sans `--from`.
        {
            let writer = f.store.writer().unwrap();
            writer
                .record_copy(&RemoteCopy {
                    folder: f.archives,
                    uid: 9,
                    message: f.messages[1],
                    flags: MessageFlags::empty(),
                    modseq: None,
                })
                .unwrap();
            writer.commit().unwrap();
        }
        let plan = f
            .store
            .request_moves(
                &MoveRequest {
                    from: None,
                    ..request(&f, &f.messages[1..2], Destination::Trash)
                },
                10,
                false,
            )
            .unwrap();
        assert_eq!(plan.refused[0].reason, SEVERAL_SOURCES);
        assert!(f.store.all_moves().unwrap().is_empty(), "rien n'est écrit");
    }

    #[test]
    fn a_trash_that_is_missing_or_ambiguous_refuses_the_whole_gesture() {
        let f = fixture();
        {
            let writer = f.store.writer().unwrap();
            writer
                .upsert_folder(f.account, "Corbeille", FolderKind::Trash)
                .unwrap();
            writer.commit().unwrap();
        }
        let outcome = f.store.request_moves(
            &request(&f, &f.messages[..1], Destination::Trash),
            10,
            false,
        );
        assert!(
            matches!(&outcome, Err(Error::MoveRefused { reason }) if reason.contains("plusieurs")),
            "{outcome:?}"
        );

        let other = fixture();
        {
            let writer = other.store.writer().unwrap();
            writer
                .upsert_folder(other.account, "Trash", FolderKind::Other)
                .unwrap();
            writer.commit().unwrap();
        }
        let outcome = other.store.request_moves(
            &request(&other, &other.messages[..1], Destination::Trash),
            10,
            false,
        );
        assert!(
            matches!(&outcome, Err(Error::MoveRefused { reason }) if reason == NO_TRASH),
            "{outcome:?}"
        );
        assert!(other.store.all_moves().unwrap().is_empty());
    }

    #[test]
    fn a_target_in_another_account_is_refused() {
        let f = fixture();
        let elsewhere = {
            let writer = f.store.writer().unwrap();
            let account = writer.upsert_account("imap", "autre").unwrap();
            let folder = writer
                .upsert_folder(account, "INBOX", FolderKind::Inbox)
                .unwrap();
            writer.commit().unwrap();
            folder
        };
        let outcome = f.store.request_moves(
            &request(&f, &f.messages[..1], Destination::Folder(elsewhere)),
            10,
            false,
        );
        assert!(
            matches!(outcome, Err(Error::MoveRefused { .. })),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_folder_to_create_is_a_path_until_it_exists() {
        let f = fixture();
        let plan = f
            .store
            .request_moves(
                &request(
                    &f,
                    &f.messages[..1],
                    Destination::Create("/Rangement/2019/".to_owned()),
                ),
                10,
                false,
            )
            .unwrap();
        assert_eq!(
            plan.staged[0].target,
            MoveTarget::Create("Rangement/2019".to_owned())
        );
        // **Un chemin que le store connaît reste un chemin à créer s'il manque.** Ce test disait
        // l'inverse — « un chemin qui existe déjà est le dossier » —, et c'est ce qui rendait
        // `--create` impuissant devant un dossier que le store garde et que le serveur a perdu :
        // la poussée refusait la ligne en conseillant `--create`. Exister dans le store ne dit
        // pas exister chez le serveur ; la poussée, qui a le `LIST`, tranche.
        let plan = f
            .store
            .request_moves(
                &request(
                    &f,
                    &f.messages[1..2],
                    Destination::Create("Archives".to_owned()),
                ),
                10,
                false,
            )
            .unwrap();
        assert_eq!(
            plan.staged[0].target,
            MoveTarget::Create("Archives".to_owned())
        );
        // Mais la source reste reconnue par son chemin.
        let plan = f
            .store
            .request_moves(
                &request(
                    &f,
                    &f.messages[2..3],
                    Destination::Create("INBOX".to_owned()),
                ),
                10,
                false,
            )
            .unwrap();
        assert!(plan.staged.is_empty(), "{plan:?}");
        assert!(plan.refused[0].reason.contains("source"), "{plan:?}");
        // Et un niveau vide n'est pas un nom.
        let outcome = f.store.request_moves(
            &request(
                &f,
                &f.messages[2..3],
                Destination::Create("A//B".to_owned()),
            ),
            10,
            false,
        );
        assert!(
            matches!(&outcome, Err(Error::MoveRefused { reason }) if reason.contains("vide")),
            "{outcome:?}"
        );

        let created = {
            let writer = f.store.writer().unwrap();
            let id = writer
                .upsert_folder(f.account, "Rangement/2019", FolderKind::Other)
                .unwrap();
            writer.commit().unwrap();
            id
        };
        assert_eq!(
            f.store
                .retarget_created(f.inbox, "Rangement/2019", created)
                .unwrap(),
            1
        );
        let row = f.store.moves_in(f.inbox, 1_000).unwrap()[0].clone();
        assert_eq!(row.target, MoveTarget::Folder(created));
    }

    #[test]
    fn a_dry_run_writes_nothing_and_plans_what_the_write_would() {
        let f = fixture();
        f.store
            .connection()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let before = crate::store::snapshot(f.store.root());
        let dry = f
            .store
            .request_moves(&request(&f, &f.messages, Destination::Trash), 10, true)
            .unwrap();
        assert_eq!(
            crate::store::snapshot(f.store.root()),
            before,
            "un --dry-run a écrit, base ou journal"
        );
        assert!(f.store.all_moves().unwrap().is_empty());

        let real = f
            .store
            .request_moves(&request(&f, &f.messages, Destination::Trash), 10, false)
            .unwrap();
        assert_eq!(
            dry, real,
            "le --dry-run n'a pas planifié ce que l'écriture a fait"
        );
    }

    #[test]
    fn a_dry_run_works_on_a_store_opened_for_reading() {
        let f = fixture();
        let reader = Store::open_reader(f.store.root()).unwrap();
        let plan = reader
            .request_moves(&request(&f, &f.messages[..1], Destination::Trash), 10, true)
            .unwrap();
        assert_eq!(plan.staged.len(), 1);
        assert!(
            reader
                .request_moves(
                    &request(&f, &f.messages[..1], Destination::Trash),
                    10,
                    false
                )
                .is_err(),
            "un lecteur a écrit un geste"
        );
    }

    #[test]
    fn a_vanished_copy_takes_its_move_with_it() {
        let f = fixture();
        f.store
            .request_moves(&request(&f, &f.messages, Destination::Trash), 10, false)
            .unwrap();
        assert_eq!(f.store.all_moves().unwrap().len(), 3);
        let writer = f.store.writer().unwrap();
        writer.forget_copy(f.inbox, 1).unwrap();
        writer.commit().unwrap();
        assert_eq!(f.store.all_moves().unwrap().len(), 2);
        let writer = f.store.writer().unwrap();
        writer.forget_copies(f.inbox).unwrap();
        writer.commit().unwrap();
        assert!(f.store.all_moves().unwrap().is_empty());
    }

    /// Annulées pendant la remoisson : l'une ne revient pas ; l'autre, que le serveur a déjà copiée,
    /// revient finir. Aucune n'est dite rendue avant.
    #[test]
    fn an_undo_during_a_renumbering_holds_except_for_what_the_push_had_begun() {
        use crate::store::filing::{Place, Receipt};

        let f = fixture();
        let to = request(&f, &f.messages[..2], Destination::Trash);
        f.store.request_moves(&to, 10, false).unwrap();
        let rows = f.store.all_moves().unwrap();
        f.store
            .claim_moves(&rows[1..], MoveState::Copying, None, 11)
            .unwrap();
        let receipt: Vec<Receipt> = rows
            .iter()
            .map(|row| Receipt {
                place: Place {
                    message: row.message,
                    folder: row.folder,
                },
                to: row.target.clone(),
                copies: 1,
            })
            .collect();

        let carried = f.store.pending_moves_by_message(f.inbox).unwrap();
        let writer = f.store.writer().unwrap();
        writer.forget_copies(f.inbox).unwrap();
        let state = SyncState {
            uidvalidity: Some(1_001),
            ..SyncState::default()
        };
        writer.set_sync_state(f.inbox, &state).unwrap();
        for (uid, message) in [(2, f.messages[0]), (10, f.messages[1])] {
            let copy = RemoteCopy {
                folder: f.inbox,
                uid,
                message,
                flags: MessageFlags::empty(),
                modseq: None,
            };
            writer.record_copy(&copy).unwrap();
        }
        writer.commit().unwrap();

        let undone = f.store.undo_moves(&receipt, 12).unwrap();
        assert_eq!((undone.busy.len(), undone.restored.len()), (2, 0));
        assert_eq!(f.store.reattach_moves(f.inbox, &carried).unwrap(), 1);
        let after = f.store.all_moves().unwrap();
        assert_eq!(after[0].message, f.messages[1]);
        assert_eq!(after[0].state, MoveState::Copying);
    }

    #[test]
    fn intents_survive_a_renumbering_by_message_with_their_state() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        // La seconde est déjà copiée : elle doit le rester, pour ne jamais recopier.
        f.store
            .claim_moves(&rows[1..], MoveState::Copying, None, 11)
            .unwrap();
        f.store
            .mark_copied(
                &[(
                    rows[1].id,
                    Some(CopiedAs {
                        uid: 40,
                        uidvalidity: 2_000,
                    }),
                )],
                12,
            )
            .unwrap();

        let carried = f.store.pending_moves_by_message(f.inbox).unwrap();
        assert_eq!(carried.len(), 2);
        // La renumérotation : tout est oublié, puis la moisson repose les copies sous d'autres
        // UID. Le premier message revient à l'UID 2 — celui qu'avait le second —, le second à
        // l'UID 10, le troisième ne revient pas.
        let writer = f.store.writer().unwrap();
        writer.forget_copies(f.inbox).unwrap();
        writer
            .set_sync_state(
                f.inbox,
                &SyncState {
                    remote_name: b"x".to_vec(),
                    uidvalidity: Some(1_001),
                    ..SyncState::default()
                },
            )
            .unwrap();
        for (uid, message) in [(2, f.messages[0]), (10, f.messages[1])] {
            writer
                .record_copy(&RemoteCopy {
                    folder: f.inbox,
                    uid,
                    message,
                    flags: MessageFlags::empty(),
                    modseq: None,
                })
                .unwrap();
        }
        writer.commit().unwrap();
        assert!(f.store.all_moves().unwrap().is_empty());

        assert_eq!(f.store.reattach_moves(f.inbox, &carried).unwrap(), 2);
        let after = f.store.all_moves().unwrap();
        let first = after.iter().find(|it| it.message == f.messages[0]).unwrap();
        assert_eq!((first.uid, first.uidvalidity), (2, 1_001));
        assert_eq!(first.state, MoveState::Pending);
        let second = after.iter().find(|it| it.message == f.messages[1]).unwrap();
        assert_eq!((second.uid, second.uidvalidity), (10, 1_001));
        assert_eq!(
            second.state,
            MoveState::Copied,
            "une copie faite est gardée"
        );
        assert_eq!(second.copied.unwrap().uid, 40);
    }

    #[test]
    fn finishing_records_the_target_copy_only_under_its_known_validity() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        let mut copied = HashMap::new();
        copied.insert(
            1,
            CopiedAs {
                uid: 50,
                uidvalidity: 2_000,
            },
        );
        // Une validité que le store ne connaît pas pour la cible : ignorée.
        copied.insert(
            2,
            CopiedAs {
                uid: 51,
                uidvalidity: 9_999,
            },
        );
        assert_eq!(f.store.finish_moves(f.inbox, &rows, &copied).unwrap(), 2);

        assert!(f.store.all_moves().unwrap().is_empty());
        // Le troisième message, et celui importé d'un mbox, qui n'a jamais eu de copie.
        assert_eq!(shown(&f), vec![f.imported, f.messages[2]]);
        assert_eq!(f.store.known_uids(f.inbox).unwrap(), vec![3]);
        assert_eq!(f.store.known_uids(f.trash).unwrap(), vec![50]);
        let trash: Vec<MessageId> = f
            .store
            .page(f.trash, None, 10)
            .unwrap()
            .into_iter()
            .map(|it| it.id)
            .collect();
        assert_eq!(trash, vec![f.messages[0]]);
    }

    #[test]
    fn finishing_keeps_a_target_copy_the_harvest_already_knows_and_never_carries_deleted() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        {
            let writer = f.store.writer().unwrap();
            // La source porte notre `\Deleted`, relu par une moisson.
            for uid in [1, 2] {
                let message = f.messages[usize::try_from(uid - 1).unwrap()];
                writer
                    .record_copy(&RemoteCopy {
                        folder: f.inbox,
                        uid,
                        message,
                        flags: MessageFlags::DELETED,
                        modseq: None,
                    })
                    .unwrap();
            }
            // La cible a déjà la copie du premier, lue par un autre client.
            writer
                .record_copy(&RemoteCopy {
                    folder: f.trash,
                    uid: 50,
                    message: f.messages[0],
                    flags: MessageFlags::SEEN,
                    modseq: Some(7),
                })
                .unwrap();
            writer
                .insert_ref(f.messages[0], f.trash, 1, MessageFlags::SEEN)
                .unwrap();
            writer.commit().unwrap();
        }
        let rows = f.store.all_moves().unwrap();
        let copied: HashMap<u32, CopiedAs> = [(1, 50), (2, 51)]
            .into_iter()
            .map(|(from, to)| {
                (
                    from,
                    CopiedAs {
                        uid: to,
                        uidvalidity: 2_000,
                    },
                )
            })
            .collect();

        assert_eq!(f.store.finish_moves(f.inbox, &rows, &copied).unwrap(), 2);

        let trash = f.store.page(f.trash, None, 10).unwrap();
        let flags_of = |message: MessageId| {
            trash
                .iter()
                .find(|it| it.id == message)
                .map(|it| it.flags)
                .unwrap()
        };
        assert_eq!(
            flags_of(f.messages[0]),
            MessageFlags::SEEN,
            "la copie que la moisson connaissait a pris les drapeaux de la source"
        );
        assert_eq!(
            flags_of(f.messages[1]),
            MessageFlags::empty(),
            "la marque de purge de la source a voyagé jusqu'à la cible"
        );
    }

    #[test]
    fn a_repeated_error_is_not_rewritten_but_still_counted() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        assert_eq!(f.store.note_move_errors(&rows, "refusé", 11).unwrap(), 1);
        let observer = Store::open_reader(f.store.root()).unwrap();
        let seen = observer.data_version().unwrap();

        assert_eq!(
            f.store.note_move_errors(&rows, "refusé", 12).unwrap(),
            1,
            "une phrase répétée ne compte plus en attente"
        );

        assert_eq!(
            f.store.move_by_id(rows[0].id).unwrap().unwrap().tried_at,
            Some(11),
            "la même phrase a été réécrite"
        );
        assert_eq!(
            observer.data_version().unwrap(),
            seen,
            "une validation pour rien"
        );
        // Une autre phrase, elle, s'écrit.
        assert_eq!(f.store.note_move_errors(&rows, "autre", 13).unwrap(), 1);
        let row = f.store.move_by_id(rows[0].id).unwrap().unwrap();
        assert_eq!(
            (row.tried_at, row.last_error.as_deref()),
            (Some(13), Some("autre"))
        );
        assert_ne!(observer.data_version().unwrap(), seen);
    }

    #[test]
    fn a_copied_row_goes_back_to_pending_only_as_it_was_read() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        let witness = Witness {
            uidvalidity: 2_000,
            uidnext: 5,
        };
        f.store
            .claim_moves(&rows, MoveState::Copying, Some(witness), 11)
            .unwrap();
        let copy = CopiedAs {
            uid: 5,
            uidvalidity: 2_000,
        };
        f.store
            .mark_copied(&[(rows[0].id, Some(copy))], 12)
            .unwrap();
        let copied = f.store.move_by_id(rows[0].id).unwrap().unwrap();

        // Lue avec une autre copie : pas rendue.
        let stale = Move {
            copied: Some(CopiedAs { uid: 6, ..copy }),
            ..copied.clone()
        };
        assert_eq!(f.store.release_copied(&[stale], "partie", 13).unwrap(), 0);
        // Une ligne `pending` ne se « rend » pas.
        assert_eq!(
            f.store
                .release_copied(std::slice::from_ref(&rows[0]), "partie", 13)
                .unwrap(),
            0
        );

        assert_eq!(
            f.store
                .release_copied(std::slice::from_ref(&copied), "partie", 14)
                .unwrap(),
            1
        );
        let row = f.store.move_by_id(rows[0].id).unwrap().unwrap();
        assert_eq!(row.state, MoveState::Pending);
        assert_eq!((row.copied, row.witness), (None, None));
        assert_eq!(row.target, MoveTarget::Folder(f.trash));
        assert_eq!(row.last_error.as_deref(), Some("partie"));
    }

    #[test]
    fn rows_survive_closing_and_reopening_the_store() {
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        f.store
            .claim_moves(&rows[1..], MoveState::Copying, None, 11)
            .unwrap();
        f.store.mark_copied(&[(rows[1].id, None)], 12).unwrap();
        let root = f.store.root().to_owned();
        drop(f.store);

        let reopened = Store::open(&root).unwrap();
        let states: Vec<MoveState> = reopened
            .all_moves()
            .unwrap()
            .into_iter()
            .map(|it| it.state)
            .collect();
        assert_eq!(states, vec![MoveState::Pending, MoveState::Copied]);
    }

    #[test]
    fn one_pusher_at_a_time_and_none_from_a_reader() {
        let f = fixture();
        let held = f.store.lock_moves().unwrap();
        assert!(held.is_some());
        let other = Store::open(f.store.root()).unwrap();
        assert!(other.lock_moves().unwrap().is_none(), "deux pousseurs");
        drop(held);
        assert!(other.lock_moves().unwrap().is_some());

        let reader = Store::open_reader(f.store.root()).unwrap();
        assert!(matches!(reader.lock_moves(), Err(Error::ReadOnly { .. })));
    }

    #[test]
    fn the_page_is_still_served_by_its_index_through_the_view() {
        let f = fixture();
        let plan: Vec<String> = f
            .store
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT m.id FROM shown_refs r JOIN messages m ON m.id = r.message_id
                  WHERE r.folder_id = ?1 AND (r.date, r.message_id) < (?2, ?3)
                  ORDER BY r.date DESC, r.message_id DESC LIMIT 100",
            )
            .unwrap()
            .query_map(params![f.inbox.0, i64::MAX, i64::MAX], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = plan.join(" | ");
        assert!(plan.contains("refs_folder_date"), "{plan}");
        assert!(plan.contains("moves_by_ref"), "{plan}");
        assert!(!plan.contains("SCAN r"), "{plan}");
        assert!(!plan.contains("TEMP B-TREE"), "un tri a réapparu : {plan}");
    }

    /// Une ligne du premier message, mise de force dans un état et avec une copie — ou sans.
    fn row_in(f: &Fixture, state: MoveState, copied: Option<CopiedAs>) -> Move {
        f.store
            .connection()
            .execute("DELETE FROM moves", [])
            .unwrap();
        f.store
            .request_moves(&request(f, &f.messages[..1], Destination::Trash), 10, false)
            .unwrap();
        let id = f.store.all_moves().unwrap()[0].id;
        f.store
            .connection()
            .execute(
                "UPDATE moves SET state = ?2, copied_uid = ?3, copied_validity = ?4 WHERE id = ?1",
                params![
                    id.0,
                    state.as_str(),
                    copied.map(|it| it.uid),
                    copied.map(|it| it.uidvalidity)
                ],
            )
            .unwrap();
        f.store.move_by_id(id).unwrap().unwrap()
    }

    /// La règle de l'annulation vit à deux endroits — le `WHERE` de `cancel_move` et
    /// `Move::cancellable`, que `moves.list` rend aux clients. Ils doivent être d'accord, état par
    /// état, copie connue ou non.
    #[test]
    fn cancelling_agrees_with_what_a_client_is_told_in_every_state() {
        let f = fixture();
        let copy = Some(CopiedAs {
            uid: 5,
            uidvalidity: 2_000,
        });
        for state in [
            MoveState::Pending,
            MoveState::Moving,
            MoveState::Copying,
            MoveState::Copied,
            MoveState::Refused,
        ] {
            for copied in [None, copy] {
                let row = row_in(&f, state, copied);
                assert_eq!(
                    f.store.cancel_move(row.id).unwrap(),
                    row.cancellable(),
                    "{state:?}, copie {copied:?}"
                );
            }
        }
        // Et ce qu'ils disent : une commande en vol, ou une copie connue, ne s'annule pas.
        assert!(!row_in(&f, MoveState::Moving, None).cancellable());
        assert!(!row_in(&f, MoveState::Copying, None).cancellable());
        assert!(!row_in(&f, MoveState::Copied, copy).cancellable());
        assert!(row_in(&f, MoveState::Copied, None).cancellable());
    }

    #[test]
    fn a_held_copy_cancelled_brings_the_message_back_to_the_list() {
        let f = fixture();
        let row = row_in(&f, MoveState::Copied, None);
        assert!(!shown(&f).contains(&row.message), "précondition : masqué");

        assert!(f.store.cancel_move(row.id).unwrap());

        assert!(shown(&f).contains(&row.message));
        assert!(f.store.all_moves().unwrap().is_empty());
    }

    /// La course entre la poussée qui vient de retrouver la copie et l'utilisateur qui annule :
    /// la première écriture gagne, et la seconde ne trouve plus la ligne telle qu'elle l'a lue.
    #[test]
    fn a_confirmation_and_a_cancel_exclude_each_other() {
        let f = fixture();
        let found = CopiedAs {
            uid: 9,
            uidvalidity: 2_000,
        };

        // L'annulation d'abord : la poussée ne confirme rien, donc ne purgera rien.
        let read = row_in(&f, MoveState::Copied, None);
        assert!(f.store.cancel_move(read.id).unwrap());
        assert!(
            f.store
                .confirm_copies(&[(read.clone(), found)], 11)
                .unwrap()
                .is_empty(),
            "une ligne annulée a été confirmée : elle serait purgée"
        );

        // La confirmation d'abord : la copie est connue, l'annulation est refusée.
        let read = row_in(&f, MoveState::Copied, None);
        let confirmed = f
            .store
            .confirm_copies(&[(read.clone(), found)], 12)
            .unwrap();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].copied, Some(found));
        assert!(!f.store.cancel_move(read.id).unwrap());
        assert_eq!(
            f.store.move_by_id(read.id).unwrap().unwrap().copied,
            Some(found)
        );

        // Lue avec une autre copie que celle du store : pas confirmée.
        let stale = Move {
            copied: Some(CopiedAs { uid: 4, ..found }),
            ..read.clone()
        };
        assert!(
            f.store
                .confirm_copies(&[(stale, found)], 13)
                .unwrap()
                .is_empty()
        );
        // Une ligne qui n'est pas `copied` ne se confirme pas.
        let copying = row_in(&f, MoveState::Copying, None);
        assert!(
            f.store
                .confirm_copies(&[(copying, found)], 14)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn holding_an_unknown_copy_forgets_its_uid_keeps_it_copied_and_does_not_rewrite() {
        let f = fixture();
        let stale = CopiedAs {
            uid: 5,
            uidvalidity: 1_999,
        };
        let read = row_in(&f, MoveState::Copied, Some(stale));
        assert!(!read.cancellable());

        assert_eq!(
            f.store
                .hold_unknown_copies(std::slice::from_ref(&read), "introuvable", 20)
                .unwrap(),
            1
        );

        let held = f.store.move_by_id(read.id).unwrap().unwrap();
        assert_eq!(held.state, MoveState::Copied);
        assert_eq!(held.copied, None, "l'UID d'une ancienne validité est resté");
        assert_eq!(held.last_error.as_deref(), Some("introuvable"));
        assert!(held.cancellable());
        // La même phrase ne se réécrit pas, et la ligne compte encore.
        assert_eq!(
            f.store
                .hold_unknown_copies(std::slice::from_ref(&held), "introuvable", 30)
                .unwrap(),
            1
        );
        assert_eq!(
            f.store.move_by_id(read.id).unwrap().unwrap().tried_at,
            Some(20)
        );
        // Une ligne qui n'est pas `copied` ne s'y prête pas.
        let pending = row_in(&f, MoveState::Pending, None);
        assert_eq!(
            f.store
                .hold_unknown_copies(&[pending], "introuvable", 40)
                .unwrap(),
            0
        );
    }

    /// Tient le verrou d'écriture du store depuis une autre connexion pendant 300 ms. Rend la main
    /// une fois le verrou **pris** : sans ce signal, le test passerait par chance.
    fn busy_writer(f: &Fixture) -> std::thread::JoinHandle<()> {
        let root = camino::Utf8PathBuf::from_path_buf(f._dir.path().to_path_buf()).unwrap();
        let (held, wait) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let other = Store::open(&root).unwrap();
            other.connection().execute_batch("BEGIN IMMEDIATE").unwrap();
            held.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(300));
            other.connection().execute_batch("COMMIT").unwrap();
        });
        wait.recv().unwrap();
        other
    }

    #[test]
    fn reattaching_waits_for_a_busy_writer_instead_of_losing_the_moves() {
        // Une transaction qui lit avant d'écrire échoue tout de suite devant un autre écrivain,
        // sans le `busy_timeout` : à la renumérotation, tous les déplacements étaient perdus.
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let carried = f.store.pending_moves_by_message(f.inbox).unwrap();
        f.store
            .connection()
            .execute("DELETE FROM moves", [])
            .unwrap();

        let other = busy_writer(&f);
        let placed = f.store.reattach_moves(f.inbox, &carried);
        other.join().unwrap();
        assert_eq!(placed.unwrap(), 2);
    }

    #[test]
    fn a_writer_that_reads_first_waits_for_a_busy_writer() {
        // Le même piège pour tout `Writer` : `upsert_folder` commence par un `SELECT`, et une
        // découverte de dossiers échouait pour un verrou d'un instant.
        let f = fixture();
        let other = busy_writer(&f);
        let outcome = f.store.writer().and_then(|writer| {
            writer.upsert_folder(f.account, "Archives", FolderKind::Archive)?;
            writer.commit()
        });
        other.join().unwrap();
        outcome.unwrap();
    }

    #[test]
    fn a_message_brought_back_by_path_is_kept_from_the_filters() {
        // `--create INBOX` depuis un autre dossier : la cible est un chemin jusqu'à la poussée, et
        // c'est elle qui découvre que ce chemin est la boîte de réception. Le geste veut dire
        // « garde-le là », comme quand la cible est un dossier connu.
        let f = fixture();
        let filtered = |message: MessageId| -> bool {
            f.store
                .connection()
                .query_row(
                    "SELECT filtered FROM messages WHERE id = ?1",
                    params![message.0],
                    |row| row.get(0),
                )
                .unwrap()
        };
        {
            let writer = f.store.writer().unwrap();
            for (uid, message) in [(8, f.messages[0]), (9, f.messages[1])] {
                writer
                    .record_copy(&RemoteCopy {
                        folder: f.archives,
                        uid,
                        message,
                        flags: MessageFlags::empty(),
                        modseq: None,
                    })
                    .unwrap();
                writer
                    .insert_ref(message, f.archives, 1_700_000_000, MessageFlags::empty())
                    .unwrap();
            }
            writer.commit().unwrap();
        }
        for (message, path) in [(f.messages[0], "Reception"), (f.messages[1], "Ailleurs")] {
            f.store
                .request_moves(
                    &MoveRequest {
                        account: f.account,
                        from: Some(f.archives),
                        messages: &[message],
                        to: Destination::Create(path.to_owned()),
                        filter: None,
                    },
                    10,
                    false,
                )
                .unwrap();
        }
        assert!(!filtered(f.messages[0]));

        f.store
            .retarget_created(f.archives, "Reception", f.inbox)
            .unwrap();
        f.store
            .retarget_created(f.archives, "Ailleurs", f.trash)
            .unwrap();
        assert!(
            filtered(f.messages[0]),
            "un filtre renverrait le message d'où il vient"
        );
        assert!(
            !filtered(f.messages[1]),
            "un geste vers un autre dossier n'examine pas le message"
        );
    }

    #[test]
    fn a_mark_made_while_the_move_was_pushed_follows_the_copy() {
        // Le clic « lu » tombe après la poussée des marques et avant la fin du déplacement : sa
        // ligne désigne l'UID source, qui disparaît. Elle doit suivre la copie, sinon le serveur
        // n'apprend jamais la marque.
        let f = fixture();
        f.store
            .request_moves(
                &request(&f, &f.messages[..2], Destination::Trash),
                10,
                false,
            )
            .unwrap();
        let rows = f.store.all_moves().unwrap();
        assert_eq!(f.store.mark_seen(f.messages[0], f.inbox, 11).unwrap(), 1);
        let copied = HashMap::from([
            (
                1,
                CopiedAs {
                    uid: 50,
                    uidvalidity: 2_000,
                },
            ),
            (
                2,
                CopiedAs {
                    uid: 51,
                    uidvalidity: 2_000,
                },
            ),
        ]);
        f.store.finish_moves(f.inbox, &rows, &copied).unwrap();

        let pending: Vec<(u32, bool)> = f
            .store
            .pending_seen(f.trash)
            .unwrap()
            .iter()
            .map(|it| (it.uid, it.seen))
            .collect();
        assert_eq!(
            pending,
            [(50, true)],
            "la marque n'a pas suivi le message, et lui seul"
        );
        assert!(
            f.store.pending_seen(f.inbox).unwrap().is_empty(),
            "la marque de la source désigne une copie qui n'existe plus"
        );
    }

    /// Un filtre actif de la boîte de réception vers `Archives`.
    fn a_filter(f: &Fixture) -> crate::store::filters::FilterId {
        f.store
            .save_filter(
                None,
                &crate::store::filters::FilterSpec {
                    account: f.account,
                    name: "un filtre".to_owned(),
                    enabled: true,
                    match_all: true,
                    conditions: vec![crate::store::filters::Condition {
                        field: crate::store::filters::Field::From,
                        operator: crate::store::filters::Operator::Is,
                        value: "a@b.c".to_owned(),
                    }],
                    target: f.archives,
                },
                1,
            )
            .unwrap()
            .id
    }

    #[test]
    fn a_renumbered_move_still_belongs_to_its_filter() {
        // Un refus du serveur se lit sur le filtre qui a demandé (`moves.filter_id`) : perdu à la
        // renumérotation, il ne s'affichait plus nulle part.
        let f = fixture();
        let filter = a_filter(&f);
        let mut asked = request(&f, &f.messages[..1], Destination::Folder(f.archives));
        asked.filter = Some(filter);
        f.store.request_moves(&asked, 10, false).unwrap();

        let carried = f.store.pending_moves_by_message(f.inbox).unwrap();
        f.store
            .connection()
            .execute("DELETE FROM moves", [])
            .unwrap();
        f.store.reattach_moves(f.inbox, &carried).unwrap();
        let rows = f.store.all_moves().unwrap();
        f.store.refuse_moves(&rows, "refusé", 11).unwrap();

        assert_eq!(
            f.store.filter_refusals(filter).unwrap(),
            [(f.messages[0], Some("refusé".to_owned()))]
        );
    }

    #[test]
    fn a_filter_never_replaces_the_target_the_user_chose() {
        // Un filtre appliqué à toute la boîte retient ses messages, puis met en file des secondes
        // plus tard. Un geste écrit entre les deux gagne : le refus est dans le `WHERE`.
        let f = fixture();
        let filter = a_filter(&f);
        let mut asked = request(&f, &f.messages[..2], Destination::Folder(f.archives));
        asked.filter = Some(filter);
        f.store
            .request_moves(
                &request(&f, &f.messages[..1], Destination::Trash),
                10,
                false,
            )
            .unwrap();

        let plan = f.store.request_moves(&asked, 11, false).unwrap();

        let target = |message: MessageId| {
            let rows = f.store.all_moves().unwrap();
            rows.into_iter()
                .find(|it| it.message == message)
                .unwrap()
                .target
        };
        assert_eq!(
            target(f.messages[0]),
            MoveTarget::Folder(f.trash),
            "le filtre a remplacé la cible du geste"
        );
        assert_eq!(plan.staged.len(), 1, "le filtre compte un message rendu");
        assert_eq!(
            plan.refused,
            Vec::new(),
            "le geste de l'utilisateur n'est pas une panne du filtre"
        );

        // Un geste **refusé** reste à l'utilisateur aussi : sa phrase attend qu'il la lise.
        let rows = f.store.all_moves().unwrap();
        let first: Vec<Move> = rows
            .into_iter()
            .filter(|it| it.message == f.messages[0])
            .collect();
        f.store.refuse_moves(&first, "refusé", 12).unwrap();
        f.store.request_moves(&asked, 13, false).unwrap();
        assert_eq!(target(f.messages[0]), MoveTarget::Folder(f.trash));

        // Le contrôle inverse : un geste remplace un filtre.
        assert_eq!(target(f.messages[1]), MoveTarget::Folder(f.archives));
        let plan = f
            .store
            .request_moves(
                &request(&f, &f.messages[1..2], Destination::Trash),
                14,
                false,
            )
            .unwrap();
        assert_eq!(plan.staged.len(), 1);
        assert_eq!(target(f.messages[1]), MoveTarget::Folder(f.trash));
    }
}
