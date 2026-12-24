//! Les gestes sur les messages, entre l'interface et le service : ranger, annuler, et les
//! déplacements qui n'ont pas abouti.
//!
//! ## Un échec n'est jamais un succès
//!
//! Une ligne ne quitte la liste que si elle est dans le reçu du service. Un service trop ancien, une
//! réponse illisible, un transport coupé : [`Answer::Failed`], qui rend la demande entière — et qui dit
//! si c'est un refus, ou si **on ne sait pas**.
//!
//! ## Rien n'est renvoyé d'office
//!
//! Après une coupure ou une réponse illisible, on ne sait pas si le service a écrit. L'interface relit
//! sa liste ; et si l'utilisateur refait le geste, la même demande rend le même reçu.

use mailapi::filing::{
    Attention, CancelledMany, FileParams, Filed, Receipt, RetriedMany, UndoParams, Undone,
};
use mailapi::method as m;
use serde_json::{Value, json};

use crate::worker::Outcome;

/// Le service ne connaît pas ces méthodes, et n'a donc rien fait.
pub const OUTDATED: &str =
    "Le service mailcore doit être mis à jour pour ranger le courrier. Rien n'a été déplacé.";

/// Le service a répondu dans une forme que cette version ne connaît pas.
pub const UNREAD: &str = "Le service mailcore a répondu autre chose que prévu";

/// Ce que l'interface demande.
#[derive(Debug, Clone)]
pub enum Ask {
    /// Ranger. `gesture` est un numéro de l'interface, rendu avec la réponse : deux gestes de suite
    /// n'échangent pas leurs reçus.
    File { gesture: u64, params: FileParams },
    /// Annuler ce geste. À redemander avec le même reçu tant que le service répond `busy` ou
    /// `unseen`.
    Undo { gesture: u64, receipt: Vec<Receipt> },
    /// Les déplacements refusés, ou qui ne partent pas.
    Attention,
    /// En retirer.
    Cancel { ids: Vec<i64> },
    /// En relancer.
    Retry { ids: Vec<i64> },
}

/// Ce que le service a répondu.
#[derive(Debug)]
pub enum Answer {
    Filed {
        gesture: u64,
        filed: Box<Filed>,
    },
    Undone {
        gesture: u64,
        undone: Box<Undone>,
    },
    Attention(Vec<Attention>),
    Cancelled(CancelledMany),
    Retried(RetriedMany),
    /// Rien à croire fait.
    Failed {
        /// La demande, telle quelle.
        ask: Box<Ask>,
        /// La phrase à montrer.
        message: String,
        /// Le service n'a pas répondu : **on ne sait pas** s'il a écrit. Relire la liste.
        transport: bool,
        /// Le service a répondu, et sa réponse ne se lit pas : **on ne sait pas** non plus.
        unread: bool,
        /// Le service est trop ancien : inutile de réessayer.
        outdated: bool,
    },
}

impl Ask {
    /// La méthode et ses paramètres.
    pub(crate) fn call(&self) -> (&'static str, Value) {
        match self {
            Self::File { params, .. } => (m::MESSAGES_FILE, json!(params)),
            Self::Undo { receipt, .. } => (
                m::MOVES_UNDO,
                json!(UndoParams {
                    receipt: receipt.clone(),
                }),
            ),
            Self::Attention => (m::MOVES_ATTENTION, Value::Null),
            Self::Cancel { ids } => (m::MOVES_CANCEL_MANY, json!({"ids": ids})),
            Self::Retry { ids } => (m::MOVES_RETRY_MANY, json!({"ids": ids})),
        }
    }

    /// Traduit ce que le service a répondu.
    pub(crate) fn answer(self, outcome: Outcome) -> Answer {
        let failed = |ask, message, transport, outdated| Answer::Failed {
            ask: Box::new(ask),
            message,
            transport,
            unread: false,
            outdated,
        };
        match outcome {
            Outcome::Done(value) => match self.decode(value) {
                Ok(answer) => answer,
                Err(_) => Answer::Failed {
                    ask: Box::new(self),
                    message: UNREAD.to_owned(),
                    transport: false,
                    unread: true,
                    outdated: false,
                },
            },
            Outcome::Unknown(_) => failed(self, OUTDATED.to_owned(), false, true),
            Outcome::Refused(message) => failed(self, message, false, false),
            Outcome::Down(message) => failed(self, message, true, false),
        }
    }

    fn decode(&self, value: Value) -> serde_json::Result<Answer> {
        Ok(match self {
            Self::File { gesture, .. } => Answer::Filed {
                gesture: *gesture,
                filed: Box::new(serde_json::from_value(value)?),
            },
            Self::Undo { gesture, .. } => Answer::Undone {
                gesture: *gesture,
                undone: Box::new(serde_json::from_value(value)?),
            },
            Self::Attention => Answer::Attention(serde_json::from_value(value)?),
            Self::Cancel { .. } => Answer::Cancelled(serde_json::from_value(value)?),
            Self::Retry { .. } => Answer::Retried(serde_json::from_value(value)?),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use mailapi::filing::{FiledTo, Item, Origin, Role, Target};

    fn asks() -> Vec<Ask> {
        vec![
            Ask::File {
                gesture: 7,
                params: FileParams {
                    items: vec![Item {
                        id: 1,
                        from: Origin::Inboxes,
                    }],
                    to: Target::Role(Role::Archive),
                    hold: true,
                },
            },
            Ask::Undo {
                gesture: 7,
                receipt: vec![Receipt {
                    message: 1,
                    folder: 2,
                    to: FiledTo::Folder(3),
                    copies: 1,
                }],
            },
            Ask::Attention,
            Ask::Cancel { ids: vec![1] },
            Ask::Retry { ids: vec![1] },
        ]
    }

    #[test]
    fn no_failure_ever_reads_as_done() {
        type Make = fn() -> Outcome;
        let cases: [(Make, bool, bool, bool); 6] = [
            (|| Outcome::Unknown("x".to_owned()), false, true, false),
            (|| Outcome::Refused("non".to_owned()), false, false, false),
            (|| Outcome::Down("coupé".to_owned()), true, false, false),
            // Ce qu'un service d'avant répondait à d'autres méthodes, ou un service d'après à
            // celles-ci : il a répondu, donc il a pu ranger. Ni fait, ni refusé.
            (|| Outcome::Done(Value::Null), false, false, true),
            (|| Outcome::Done(json!(true)), false, false, true),
            (|| Outcome::Done(json!({"staged": [1]})), false, false, true),
        ];
        for ask in asks() {
            for (outcome, down, old, odd) in cases {
                let label = format!("{ask:?} / {:?}", outcome());
                match ask.clone().answer(outcome()) {
                    Answer::Failed {
                        transport,
                        unread,
                        outdated,
                        message,
                        ..
                    } => {
                        assert_eq!((transport, outdated, unread), (down, old, odd), "{label}");
                        assert_eq!(message == OUTDATED, old, "{label}");
                    }
                    other => panic!("{label} : {other:?}"),
                }
            }
        }
    }

    #[test]
    fn a_failed_gesture_comes_back_whole() {
        let Answer::Failed { ask, .. } = asks().remove(0).answer(Outcome::Down("coupé".to_owned()))
        else {
            panic!("un transport coupé n'est pas un succès")
        };
        assert!(matches!(*ask, Ask::File { gesture: 7, params } if params.items.len() == 1));
    }
}
