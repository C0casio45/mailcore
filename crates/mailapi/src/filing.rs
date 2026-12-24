//! Ranger et annuler, tel que ça traverse le fil : `messages.file`, `moves.undo`,
//! `moves.attention`, `moves.cancel_many`, `moves.retry_many`.
//!
//! Des **méthodes neuves** plutôt que des champs de plus aux anciennes : un service d'avant répond
//! « méthode inconnue » et ne fait rien. Un champ de plus, il l'ignorerait en répondant « fait ».
//!
//! Les demandes refusent tout champ inconnu, pour la même raison dans l'autre sens. Une réponse, elle,
//! **les ignore** — les refuser ferait dire « pas rangé » d'un rangement fait — et n'a que des champs
//! obligatoires là où une absence mentirait. Un reçu est les deux : voir [`Receipt`].

use mailcore::store::filing as store;
use mailcore::store::moves::MoveTarget;
use mailcore::{AccountId, FolderId, MessageId};
use serde::{Deserialize, Serialize};

/// Un rôle de dossier : `archive`, `trash`, `junk`, `inbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Les archives.
    Archive,
    /// La corbeille.
    Trash,
    /// Les indésirables.
    Junk,
    /// La boîte de réception.
    Inbox,
}

impl From<Role> for store::Role {
    fn from(it: Role) -> Self {
        match it {
            Role::Archive => Self::Archive,
            Role::Trash => Self::Trash,
            Role::Junk => Self::Junk,
            Role::Inbox => Self::Inbox,
        }
    }
}

impl From<store::Role> for Role {
    fn from(it: store::Role) -> Self {
        match it {
            store::Role::Archive => Self::Archive,
            store::Role::Trash => Self::Trash,
            store::Role::Junk => Self::Junk,
            store::Role::Inbox => Self::Inbox,
        }
    }
}

/// D'où part un message : `{"folder": 5}`, `"inboxes"` ou `"anywhere"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Le dossier affiché.
    Folder(i64),
    /// Toutes les boîtes de réception qui l'ont : l'accueil.
    Inboxes,
    /// Une recherche ou un fil : les boîtes de réception, sinon le seul dossier qui l'a.
    Anywhere,
}

/// Un message à ranger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    /// Le message.
    pub id: i64,
    /// D'où il part.
    pub from: Origin,
}

/// Où ranger : `{"role": "archive"}`, `{"folder": 12}` ou
/// `{"create": {"account": 1, "path": "Factures"}}`. Une seule cible, par construction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// Le dossier de ce rôle, dans le compte de chaque message.
    Role(Role),
    /// Un dossier.
    Folder(i64),
    /// Un dossier à créer s'il n'existe pas.
    Create {
        /// Le compte.
        account: i64,
        /// Son chemin, séparé par `/`.
        path: String,
    },
}

/// Paramètres de `messages.file`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileParams {
    /// Les messages, mille au plus.
    pub items: Vec<Item>,
    /// La cible.
    pub to: Target,
    /// Vrai pour laisser le délai d'annulation courir avant de toucher au serveur.
    pub hold: bool,
}

/// Paramètres de `moves.undo` : le reçu de `messages.file`, tel quel, en entier ou en partie.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UndoParams {
    /// Ce qu'il faut annuler.
    #[serde(deserialize_with = "strict_receipt")]
    pub receipt: Vec<Receipt>,
}

/// Paramètres de `moves.cancel_many` et `moves.retry_many` : des lignes de `moves.attention` ou de
/// `moves.list`, mille au plus.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManyParams {
    /// Les lignes.
    pub ids: Vec<i64>,
}

/// La cible d'un reçu : `{"folder": 12}` ou `{"create": "Factures"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FiledTo {
    /// Un dossier.
    Folder(i64),
    /// Le chemin d'un dossier à créer, tel qu'il sera demandé au serveur.
    Create(String),
}

/// Ce qui est pris, et de quoi l'annuler.
///
/// Rendu par `messages.file`, il laisse passer un champ qu'il ne connaît pas ; renvoyé à `moves.undo`,
/// il le refuse, comme toute demande.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Le message.
    pub message: i64,
    /// Son dossier d'origine.
    pub folder: i64,
    /// Où il va.
    pub to: FiledTo,
    /// Combien de copies partent.
    pub copies: u32,
}

/// Le reçu d'une demande : le même, sans rien d'inconnu.
fn strict_receipt<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<Receipt>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        message: i64,
        folder: i64,
        to: FiledTo,
        copies: u32,
    }
    let read = Vec::<Strict>::deserialize(from)?.into_iter();
    Ok(read
        .map(|it| Receipt {
            message: it.message,
            folder: it.folder,
            to: it.to,
            copies: it.copies,
        })
        .collect())
}

/// Un message dans un dossier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Place {
    /// Le message.
    pub message: i64,
    /// Le dossier.
    pub folder: i64,
}

/// Un message qui n'a pas été pris.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// Le message.
    pub message: i64,
    /// Le dossier, quand il y en a un.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<i64>,
    /// La raison, pour choisir un geste : `gmail_archive`, `local_only`, `in_progress`… Voir
    /// `mailcore::store::filing::RefusalCode`.
    pub code: String,
    /// La phrase à montrer.
    pub reason: String,
}

/// Un compte dont le rôle demandé ne désigne pas un dossier et un seul. **Rien n'a bougé** pour ces
/// messages : l'utilisateur choisit, puis la demande est refaite avec un dossier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undecided {
    /// Le compte.
    pub account: i64,
    /// Le rôle cherché.
    pub role: Role,
    /// Les dossiers qui pourraient convenir ; vide quand il n'y en a aucun.
    pub candidates: Vec<i64>,
    /// Les messages qui attendent.
    pub messages: Vec<i64>,
    /// La phrase à montrer.
    pub reason: String,
}

/// Ce que `messages.file` rend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filed {
    /// Combien de secondes le geste reste annulable sans que le fournisseur en sache rien. Zéro :
    /// c'est déjà en route. À afficher tel quel, jamais une constante du client.
    pub hold: i64,
    /// Ce qui est pris. **Seuls ces messages quittent la liste.**
    pub receipt: Vec<Receipt>,
    /// Ce qui ne l'est pas.
    pub refused: Vec<Refusal>,
    /// Les comptes où il faut choisir un dossier.
    pub undecided: Vec<Undecided>,
    /// Les exemplaires restés dans la boîte de réception d'un autre compte que celui de la cible.
    pub elsewhere: Vec<Place>,
    /// Les synchronisations mises en file ; vide pendant la retenue, ou si un job en file couvre.
    pub jobs: Vec<u64>,
}

/// Ce que `moves.undo` rend. Chaque message du reçu est dans une liste et une seule — sauf
/// `copy_may_exist`, qui précise `restored`.
///
/// `busy` et `unseen` se redemandent avec le même reçu, à chaque changement du store et pendant un
/// temps borné ; `returning` devient `restored` quand le retour est fait. Rejouer un reçu est sans
/// danger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undone {
    /// De nouveau à sa place.
    pub restored: Vec<Place>,
    /// Le retour est demandé au fournisseur.
    pub returning: Vec<Place>,
    /// En train de partir : rien n'a été fait.
    pub busy: Vec<Place>,
    /// Parti, pas encore vu à l'arrivée : rien n'a été fait.
    pub unseen: Vec<Place>,
    /// Un geste plus récent l'a remplacé.
    pub superseded: Vec<Place>,
    /// Revenus, mais dont une copie peut rester dans la cible.
    pub copy_may_exist: Vec<Place>,
    /// Le retour est impossible.
    pub refused: Vec<Refusal>,
    /// Les synchronisations mises en file.
    pub jobs: Vec<u64>,
}

/// Une ligne à montrer : refusée, ou pas partie depuis deux minutes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attention {
    /// La ligne, comme dans `moves.list`.
    #[serde(flatten)]
    pub row: crate::dto::Move,
    /// Le sujet du message.
    pub subject: String,
    /// L'adresse de l'expéditeur.
    pub from_addr: String,
    /// Son nom.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_name: Option<String>,
}

/// Ce que `moves.cancel_many` rend. Une ligne demandée et absente était déjà partie, ou n'existe
/// plus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelledMany {
    /// Les lignes retirées.
    pub cancelled: Vec<i64>,
    /// Parmi elles, celles dont une copie peut rester dans la cible.
    pub copy_may_exist: Vec<i64>,
}

/// Ce que `moves.retry_many` rend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetriedMany {
    /// Les lignes relancées ; seules les refusées le sont.
    pub retried: Vec<i64>,
    /// Les synchronisations mises en file.
    pub jobs: Vec<u64>,
}

impl From<&Item> for (MessageId, store::Origin) {
    fn from(it: &Item) -> Self {
        let from = match it.from {
            Origin::Folder(folder) => store::Origin::Folder(FolderId(folder)),
            Origin::Inboxes => store::Origin::Inboxes,
            Origin::Anywhere => store::Origin::Anywhere,
        };
        (MessageId(it.id), from)
    }
}

impl From<Target> for store::Target {
    fn from(it: Target) -> Self {
        match it {
            Target::Role(role) => Self::Role(role.into()),
            Target::Folder(folder) => Self::Folder(FolderId(folder)),
            Target::Create { account, path } => Self::Create {
                account: AccountId(account),
                path,
            },
        }
    }
}

impl From<&Receipt> for store::Receipt {
    fn from(it: &Receipt) -> Self {
        Self {
            place: store::Place {
                message: MessageId(it.message),
                folder: FolderId(it.folder),
            },
            to: match &it.to {
                FiledTo::Folder(folder) => MoveTarget::Folder(FolderId(*folder)),
                FiledTo::Create(path) => MoveTarget::Create(path.clone()),
            },
            copies: it.copies,
        }
    }
}

impl From<&store::Receipt> for Receipt {
    fn from(it: &store::Receipt) -> Self {
        Self {
            message: it.place.message.0,
            folder: it.place.folder.0,
            to: match &it.to {
                MoveTarget::Folder(folder) => FiledTo::Folder(folder.0),
                MoveTarget::Create(path) => FiledTo::Create(path.clone()),
            },
            copies: it.copies,
        }
    }
}

impl From<store::Place> for Place {
    fn from(it: store::Place) -> Self {
        Self {
            message: it.message.0,
            folder: it.folder.0,
        }
    }
}

impl From<store::FileRefusal> for Refusal {
    fn from(it: store::FileRefusal) -> Self {
        Self {
            message: it.message.0,
            folder: it.folder.map(|it| it.0),
            code: it.code.as_str().to_owned(),
            reason: it.reason,
        }
    }
}

impl From<store::Undecided> for Undecided {
    fn from(it: store::Undecided) -> Self {
        Self {
            account: it.account.0,
            role: it.role.into(),
            candidates: it.candidates.into_iter().map(|it| it.0).collect(),
            messages: it.messages.into_iter().map(|it| it.0).collect(),
            reason: it.reason,
        }
    }
}

fn places(found: Vec<store::Place>) -> Vec<Place> {
    found.into_iter().map(Place::from).collect()
}

impl Filed {
    /// Ce que le store a fait, avec la retenue appliquée et les jobs mis en file.
    #[must_use]
    pub fn new(it: store::Filed, hold: i64, jobs: Vec<u64>) -> Self {
        Self {
            hold,
            receipt: it.receipt.iter().map(Receipt::from).collect(),
            refused: it.refused.into_iter().map(Refusal::from).collect(),
            undecided: it.undecided.into_iter().map(Undecided::from).collect(),
            elsewhere: places(it.elsewhere),
            jobs,
        }
    }
}

impl Undone {
    /// Ce que le store a tranché, avec les jobs mis en file.
    #[must_use]
    pub fn new(it: store::Undone, jobs: Vec<u64>) -> Self {
        Self {
            restored: places(it.restored),
            returning: places(it.returning),
            busy: places(it.busy),
            unseen: places(it.unseen),
            superseded: places(it.superseded),
            copy_may_exist: places(it.copy_may_exist),
            refused: it.refused.into_iter().map(Refusal::from).collect(),
            jobs,
        }
    }
}

impl From<store::Attention> for Attention {
    fn from(it: store::Attention) -> Self {
        Self {
            row: crate::dto::Move::new(&it.row),
            subject: it.subject,
            from_addr: it.from_addr,
            from_name: it.from_name,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_shapes_on_the_wire_are_the_documented_ones() {
        let params: FileParams = serde_json::from_value(json!({
            "items": [
                {"id": 1, "from": {"folder": 5}},
                {"id": 2, "from": "inboxes"},
                {"id": 3, "from": "anywhere"},
            ],
            "to": {"role": "archive"},
            "hold": true,
        }))
        .unwrap();
        assert_eq!(params.items[0].from, Origin::Folder(5));
        assert_eq!(params.to, Target::Role(Role::Archive));
        let to: Target =
            serde_json::from_value(json!({"create": {"account": 1, "path": "Factures"}})).unwrap();
        assert!(matches!(to, Target::Create { account: 1, .. }));
        assert_eq!(
            serde_json::to_value(Receipt {
                message: 1,
                folder: 5,
                to: FiledTo::Folder(9),
                copies: 1,
            })
            .unwrap(),
            json!({"message": 1, "folder": 5, "to": {"folder": 9}, "copies": 1})
        );
    }

    #[test]
    fn two_targets_a_missing_hold_or_an_unknown_field_are_refused() {
        let good = json!({"items": [], "to": {"folder": 1}, "hold": true});
        assert!(serde_json::from_value::<FileParams>(good.clone()).is_ok());
        for (field, value) in [
            ("to", json!({"folder": 1, "role": "trash"})),
            ("to", json!({"role": "sent"})),
            ("neuf", json!(1)),
        ] {
            let mut bad = good.clone();
            bad[field] = value;
            assert!(
                serde_json::from_value::<FileParams>(bad).is_err(),
                "{field}"
            );
        }
        assert!(
            serde_json::from_value::<FileParams>(json!({"items": [], "to": {"folder": 1}}))
                .is_err()
        );
    }

    /// Un service plus récent ajoute un champ partout : ce qui est fait se lit comme fait.
    #[test]
    fn a_field_added_later_does_not_hide_what_was_done() {
        let place = json!({"message": 1, "folder": 5, "neuf": 1});
        let refusal =
            json!({"message": 2, "folder": 5, "code": "neuf", "reason": "non", "neuf": 1});
        let receipt = json!({
            "message": 1, "folder": 5, "to": {"folder": 9}, "copies": 1, "neuf": {"a": 1},
        });
        let filed: Filed = serde_json::from_value(json!({
            "hold": 7, "receipt": [receipt], "refused": [refusal],
            "undecided": [{"account": 1, "role": "archive", "candidates": [], "messages": [3],
                "reason": "laquelle", "neuf": 1}],
            "elsewhere": [place], "jobs": [], "neuf": 1,
        }))
        .unwrap();
        assert_eq!(filed.receipt[0].message, 1);
        let undone: Undone = serde_json::from_value(json!({
            "restored": [place], "returning": [], "busy": [], "unseen": [], "superseded": [],
            "copy_may_exist": [], "refused": [refusal], "jobs": [], "neuf": 1,
        }))
        .unwrap();
        assert_eq!(undone.restored.len(), 1);

        // Ce que ce client renvoie est ce que le service attend ; une demande, elle, reste stricte.
        let sent = json!(UndoParams {
            receipt: filed.receipt
        });
        assert!(serde_json::from_value::<UndoParams>(sent).is_ok());
        assert!(serde_json::from_value::<UndoParams>(json!({"receipt": [receipt]})).is_err());
    }

    #[test]
    fn an_answer_that_is_not_ours_does_not_read_as_done() {
        for answer in [json!(null), json!({}), json!(true), json!({"staged": [1]})] {
            assert!(serde_json::from_value::<Filed>(answer.clone()).is_err());
            assert!(serde_json::from_value::<Undone>(answer).is_err());
        }
    }
}
