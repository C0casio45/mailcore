//! Ranger et annuler : `messages.file`, `moves.undo`, `moves.attention`, et les gestes de groupe.
//!
//! Le geste écrit des lignes et rend la main ; c'est un job `Sync` qui parle au fournisseur, demandé
//! par le berger ([`crate::moves::Shepherd`]) à la fin de la retenue, ou tout de suite sans elle.

use mailapi::filing as wire;
use mailapi::jsonrpc::{self, Error};
use mailcore::AccountId;
use mailcore::store::filing::{FILE_LIMIT, HOLD, Undone};
use mailcore::store::moves::{MoveId, MoveState};
use serde_json::Value;

use super::{Api, encode, unix_now};

/// Un refus du store traverse avec sa phrase ; le reste va au journal.
fn failed(source: mailcore::Error, what: &'static str) -> Error {
    match source {
        mailcore::Error::MoveRefused { reason } => Error::invalid_params(reason),
        other => {
            tracing::warn!(source = %other, "{what}");
            Error::new(jsonrpc::INTERNAL_ERROR, what)
        }
    }
}

fn params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, Error> {
    serde_json::from_value(params).map_err(Error::invalid_params)
}

impl Api {
    /// Met en file une synchronisation par compte, sauf si un job **en file** le couvre.
    fn sync_accounts(&self, accounts: &[AccountId]) -> Vec<u64> {
        accounts
            .iter()
            .filter(|it| !crate::watch::covered(&self.jobs.list(), it.0))
            .filter_map(|it| {
                self.jobs
                    .enqueue(crate::jobs::Kind::Sync {
                        account: Some(it.0),
                    })
                    // Les lignes sont écrites : la synchronisation périodique les poussera.
                    .inspect_err(|source| {
                        tracing::warn!(compte = it.0, %source, "synchronisation non mise en file");
                    })
                    .ok()
            })
            .collect()
    }

    /// `messages.file` : range des messages, tous comptes confondus.
    pub(super) async fn messages_file(&self, value: Value) -> Result<Value, Error> {
        let request: wire::FileParams = params(value)?;
        let hold = if request.hold { HOLD } else { 0 };
        let filed = self
            .read(move |mailbox| {
                let items: Vec<_> = request.items.iter().map(Into::into).collect();
                mailbox
                    .store()
                    .file_messages(&items, &request.to.into(), unix_now(), hold)
                    .map_err(|it| failed(it, "le rangement n'a pas pu être écrit"))
            })
            .await?;
        let jobs = if hold == 0 {
            self.sync_accounts(&filed.accounts)
        } else {
            if let Some(shepherd) = &self.shepherd {
                shepherd.nudge();
            }
            Vec::new()
        };
        encode(&wire::Filed::new(filed, hold, jobs))
    }

    /// `moves.undo` : annule un geste d'après son reçu. C'est le store qui dit ce que chaque message
    /// est devenu.
    pub(super) async fn moves_undo(&self, value: Value) -> Result<Value, Error> {
        let request: wire::UndoParams = params(value)?;
        let undone = self
            .read(move |mailbox| {
                let receipt: Vec<_> = request.receipt.iter().map(Into::into).collect();
                mailbox
                    .store()
                    .undo_moves(&receipt, unix_now())
                    .map_err(|it| failed(it, "l'annulation n'a pas pu être écrite"))
            })
            .await?;
        if let Some(shepherd) = &self.shepherd {
            shepherd.nudge();
        }
        let jobs = self.sync_accounts(&to_sync(&undone, &self.jobs.list()));
        encode(&wire::Undone::new(undone, jobs))
    }

    /// `moves.attention` : les déplacements refusés, ou pas partis depuis deux minutes.
    pub(super) async fn moves_attention(&self) -> Result<Value, Error> {
        let rows = self
            .read(|mailbox| {
                mailbox
                    .store()
                    .moves_needing_attention(unix_now())
                    .map_err(|it| failed(it, "la file des déplacements est illisible"))
            })
            .await?;
        let rows: Vec<wire::Attention> = rows.into_iter().map(Into::into).collect();
        encode(&rows)
    }

    /// `moves.cancel_many`.
    pub(super) async fn moves_cancel_many(&self, value: Value) -> Result<Value, Error> {
        let ids = many(value)?;
        let cancelled = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .cancel_moves(&ids)
                    .map_err(|it| failed(it, "l'annulation n'a pas pu être écrite"))
            })
            .await?;
        encode(&wire::CancelledMany {
            cancelled: cancelled.iter().map(|it| it.0.0).collect(),
            copy_may_exist: cancelled
                .iter()
                .filter(|it| it.1 == MoveState::Copied)
                .map(|it| it.0.0)
                .collect(),
        })
    }

    /// `moves.retry_many`.
    pub(super) async fn moves_retry_many(&self, value: Value) -> Result<Value, Error> {
        let ids = many(value)?;
        let retried = self
            .read(move |mailbox| {
                mailbox
                    .store()
                    .retry_moves(&ids, unix_now())
                    .map_err(|it| failed(it, "la relance n'a pas pu être écrite"))
            })
            .await?;
        let mut accounts: Vec<AccountId> = retried.iter().map(|it| it.1).collect();
        accounts.sort_unstable_by_key(|it| it.0);
        accounts.dedup();
        encode(&wire::RetriedMany {
            retried: retried.iter().map(|it| it.0.0).collect(),
            jobs: self.sync_accounts(&accounts),
        })
    }
}

/// Les comptes à synchroniser après une annulation.
///
/// Pendant une remoisson, la même demande revient jusqu'à sa fin : celle qui tourne suffit, et la demande
/// n'en met pas une de plus en file.
fn to_sync(undone: &Undone, jobs: &[crate::jobs::Snapshot]) -> Vec<AccountId> {
    let mut accounts = undone.accounts.clone();
    for &account in &undone.remaking {
        if !accounts.contains(&account) && !crate::watch::under_way(jobs, account.0) {
            accounts.push(account);
        }
    }
    accounts
}

fn many(value: Value) -> Result<Vec<MoveId>, Error> {
    let request: wire::ManyParams = params(value)?;
    if request.ids.len() > FILE_LIMIT {
        return Err(Error::invalid_params(format!(
            "{FILE_LIMIT} lignes au plus à la fois"
        )));
    }
    Ok(request.ids.into_iter().map(MoveId).collect())
}

#[cfg(test)]
mod tests {
    use super::{AccountId, Undone, to_sync};
    use crate::jobs::{Kind, Snapshot, State};

    #[test]
    fn an_undo_waiting_for_a_remake_does_not_queue_a_sync_behind_the_running_one() {
        let running = [Snapshot {
            id: 1,
            kind: Kind::Sync { account: Some(4) },
            state: State::Running,
            done: 0,
            total: 0,
            message: None,
            queued_at: 0,
            finished_at: None,
            filter: None,
            accounts: Vec::new(),
        }];
        let remaking = Undone {
            remaking: vec![AccountId(4), AccountId(5)],
            ..Undone::default()
        };
        assert_eq!(to_sync(&remaking, &running), [AccountId(5)]);
        // Rien ne tourne : la remoisson s'est arrêtée en route, il faut la reprendre.
        assert_eq!(to_sync(&remaking, &[]), [AccountId(4), AccountId(5)]);
        // Un retour à pousser, lui, veut une synchronisation qui n'a pas commencé.
        let returning = Undone {
            accounts: vec![AccountId(4)],
            ..remaking
        };
        assert_eq!(to_sync(&returning, &running), [AccountId(4), AccountId(5)]);
    }
}
