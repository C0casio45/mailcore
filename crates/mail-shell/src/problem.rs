//! Ce qui empêche le courrier d'arriver, en une ligne au-dessus de la liste, avec le geste qui
//! répare.
//!
//! **Une seule ligne, la plus grave.** Et seulement ce qu'on sait : le service ne dit pas
//! pourquoi une relève a échoué, donc cette ligne ne parle pas de mot de passe refusé — elle le
//! ferait à tort à chaque coupure du réseau.

use mailapi::dto;

use crate::names::Names;
use crate::settings::AccountDetail;

/// Ce que le bouton fait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fix {
    /// Reparler au service tout de suite.
    Retry,
    /// Ouvrir les comptes.
    Accounts,
    /// Montrer ce qui a échoué.
    Activity,
}

impl Fix {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Retry => "Réessayer",
            Self::Accounts => "Corriger",
            Self::Activity => "Voir",
        }
    }
}

/// La ligne : ce qui ne va pas, ce que ça change, et le geste.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub what: String,
    pub then: String,
    pub fix: Fix,
}

/// Ce compte n'a pas de quoi ouvrir sa boîte. Un compte en pause est un choix, et un compte
/// importé n'a rien à ouvrir : ni l'un ni l'autre n'est un problème.
pub fn locked(account: &AccountDetail) -> bool {
    account.enabled && !account.auth.is_empty() && !account.secret
}

/// Le plus grave de ce qu'on sait. `offline` : depuis quelle heure le service ne répond plus.
pub fn gravest(
    offline: Option<&str>,
    details: &[AccountDetail],
    jobs: &[dto::Job],
    names: &Names,
) -> Option<Problem> {
    if let Some(since) = offline {
        return Some(Problem {
            what: format!("Hors ligne depuis {since}."),
            then: "La liste reste lisible ; ouvrir un message et chercher attendront.".to_owned(),
            fix: Fix::Retry,
        });
    }
    let mut out = details.iter().filter(|it| locked(it));
    if let Some(first) = out.next() {
        let name = names.short(Some(first.id), &first.name);
        let more = match out.count() {
            0 => String::new(),
            1 => " et un autre compte".to_owned(),
            n => format!(" et {n} autres comptes"),
        };
        let why = if first.auth == "oauth2" {
            "accès pas autorisé"
        } else {
            "mot de passe manquant"
        };
        return Some(Problem {
            what: format!("{name}{more} : {why}."),
            then: "Rien n'arrive plus.".to_owned(),
            fix: Fix::Accounts,
        });
    }
    // Les tâches arrivent dans l'ordre du service : la plus récente est celle qui dit l'état.
    let last = jobs
        .iter()
        .filter(|it| it.kind == "sync" && it.finished_at.is_some())
        .max_by_key(|it| it.id)?;
    (last.state == "failed").then(|| Problem {
        what: "La dernière relève du courrier a échoué.".to_owned(),
        then: String::new(),
        fix: Fix::Activity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(id: i64, auth: &str, secret: bool) -> AccountDetail {
        AccountDetail {
            id,
            name: format!("Compte {id}"),
            auth: auth.to_owned(),
            secret,
            enabled: true,
            server: "imap.exemple.fr:993".to_owned(),
            username: "moi".to_owned(),
            security: "tls".to_owned(),
            submission: None,
        }
    }

    fn sync(id: u64, state: &str) -> dto::Job {
        dto::Job {
            id,
            kind: "sync".to_owned(),
            state: state.to_owned(),
            done: 0,
            total: 0,
            fraction: None,
            message: None,
            queued_at: 1,
            finished_at: (state != "running").then_some(2),
            filter: None,
        }
    }

    #[test]
    fn the_gravest_problem_is_said_alone_with_its_remedy() {
        let names = Names::default();
        let missing = [detail(1, "password", true), detail(2, "password", false)];
        let failed = [sync(3, "failed")];
        let fix = |offline, details: &[AccountDetail], jobs: &[dto::Job]| {
            gravest(offline, details, jobs, &names).map(|it| it.fix)
        };
        assert_eq!(fix(Some("14:05"), &missing, &failed), Some(Fix::Retry));
        assert_eq!(fix(None, &missing, &failed), Some(Fix::Accounts));
        assert_eq!(fix(None, &missing[..1], &failed), Some(Fix::Activity));
        assert_eq!(fix(None, &missing[..1], &[]), None);
        let said = gravest(None, &missing, &[], &names).map(|it| it.what);
        assert_eq!(said.as_deref(), Some("Compte 2 : mot de passe manquant."));
    }

    #[test]
    fn a_choice_or_an_old_failure_is_not_a_problem() {
        let paused = AccountDetail {
            enabled: false,
            ..detail(1, "password", false)
        };
        let names = Names::default();
        assert_eq!(gravest(None, &[paused], &[], &names), None);
        // Un compte importé.
        assert_eq!(gravest(None, &[detail(1, "", false)], &[], &names), None);
        // Réussie depuis, ou en train de recommencer.
        let jobs = [sync(5, "done"), sync(4, "failed")];
        assert_eq!(gravest(None, &[], &jobs, &names), None);
        let jobs = [sync(6, "running"), sync(5, "failed")];
        let said = gravest(None, &[], &jobs, &names).map(|it| it.fix);
        assert_eq!(said, Some(Fix::Activity), "elle n'a pas encore réussi");
    }
}
