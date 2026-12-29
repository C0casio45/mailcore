//! Ce qui empêche le courrier d'arriver, en une ligne au-dessus de la liste, avec le geste qui
//! répare.
//!
//! **Une seule ligne, la plus grave.** Et seulement ce qu'on sait : « mot de passe refusé » et
//! « vérifiez la connexion » se disent sur [`dto::Job::accounts`], où le service écrit ce qui est arrivé
//! à chaque compte, jamais sur les mots de sa phrase. Un service qui ne l'écrit pas n'a droit qu'à « la
//! relève a échoué ».

use mailapi::dto::{self, Fate};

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

/// Le dernier sort connu de chaque compte qu'on relève encore, s'il est à réparer : une réussite plus
/// récente l'efface, une coupure ne prouve rien.
fn refused(accounts: &[dto::Account], jobs: &[dto::Job]) -> Vec<dto::AccountFate> {
    let mut jobs: Vec<&dto::Job> = jobs.iter().filter(|it| is_done(it)).collect();
    jobs.sort_by_key(|it| std::cmp::Reverse(it.id));
    let last = |account: i64| {
        let fates = jobs.iter().flat_map(|it| &it.accounts);
        let mut fates = fates.filter(|it| it.account == account);
        fates.find(|it| !matches!(it.fate, Fate::Network | Fate::Other))
    };
    accounts
        .iter()
        .filter(|it| it.enabled)
        .filter_map(|it| last(it.id))
        .filter(|it| it.fate != Fate::Read)
        .copied()
        .collect()
}

/// Une synchronisation finie, réussie ou non.
fn is_done(job: &dto::Job) -> bool {
    job.kind == "sync" && job.finished_at.is_some()
}

fn and_others(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " et un autre compte".to_owned(),
        n => format!(" et {n} autres comptes"),
    }
}

/// Le plus grave de ce qu'on sait. `offline` : depuis quelle heure le service ne répond plus.
pub fn gravest(
    offline: Option<&str>,
    accounts: &[dto::Account],
    details: &[AccountDetail],
    jobs: &[dto::Job],
    names: &Names,
) -> Option<Problem> {
    if let Some(since) = offline {
        return Some(Problem {
            what: format!("Hors ligne depuis {since}."),
            then: "Ouvrir un message et chercher attendront.".to_owned(),
            fix: Fix::Retry,
        });
    }
    let mut out = details.iter().filter(|it| locked(it));
    if let Some(first) = out.next() {
        let name = names.short(Some(first.id), &first.name);
        let more = and_others(out.count());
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
    let refused = refused(accounts, jobs);
    if let Some(first) = refused.first() {
        let name = accounts.iter().find(|it| it.id == first.account);
        let name = names.short(Some(first.account), name.map_or("", |it| &it.name));
        // Seulement ceux qui ont la même raison : la phrase n'en dit qu'une.
        let alike = refused.iter().filter(|it| it.fate == first.fate).count();
        let more = and_others(alike - 1);
        let why = match first.fate {
            Fate::Password => "mot de passe refusé",
            Fate::Missing => "mot de passe manquant",
            Fate::Insecure => "connexion sécurisée impossible",
            _ => "accès pas autorisé",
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
        .filter(|it| is_done(it))
        .max_by_key(|it| it.id)?;
    if last.state != "failed" {
        return None;
    }
    let cut = !last.accounts.is_empty() && last.accounts.iter().all(|it| it.fate == Fate::Network);
    Some(if cut {
        Problem {
            what: "Les serveurs de courrier ne répondent pas.".to_owned(),
            then: "Vérifiez la connexion à Internet : mailcore réessaiera.".to_owned(),
            fix: Fix::Activity,
        }
    } else {
        Problem {
            what: "La dernière relève du courrier a échoué.".to_owned(),
            then: String::new(),
            fix: Fix::Activity,
        }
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
            accounts: Vec::new(),
        }
    }

    #[test]
    fn the_gravest_problem_is_said_alone_with_its_remedy() {
        let names = Names::default();
        let missing = [detail(1, "password", true), detail(2, "password", false)];
        let failed = [sync(3, "failed")];
        let fix = |offline, details: &[AccountDetail], jobs: &[dto::Job]| {
            gravest(offline, &[], details, jobs, &names).map(|it| it.fix)
        };
        assert_eq!(fix(Some("14:05"), &missing, &failed), Some(Fix::Retry));
        assert_eq!(fix(None, &missing, &failed), Some(Fix::Accounts));
        assert_eq!(fix(None, &missing[..1], &failed), Some(Fix::Activity));
        assert_eq!(fix(None, &missing[..1], &[]), None);
        let said = gravest(None, &[], &missing, &[], &names).map(|it| it.what);
        assert_eq!(said.as_deref(), Some("Compte 2 : mot de passe manquant."));
    }

    /// Une relève finie, et le sort de chaque compte tel que le service l'écrit.
    fn told(id: u64, state: &str, fates: &[(i64, &str)]) -> dto::Job {
        let accounts: Vec<_> = fates
            .iter()
            .map(|(account, fate)| serde_json::json!({"account": account, "fate": fate}))
            .collect();
        let mut job = serde_json::to_value(sync(id, state)).unwrap_or_default();
        job["accounts"] = accounts.into();
        serde_json::from_value(job).unwrap_or_else(|source| panic!("{source}"))
    }

    fn account(id: i64) -> dto::Account {
        dto::Account {
            id,
            name: format!("Compte {id}"),
            address: None,
            can_send: true,
            enabled: true,
        }
    }

    #[test]
    fn a_refused_password_is_not_an_outage() {
        let names = Names::default();
        let two = [account(1), account(2)];
        let said = |accounts: &[dto::Account], jobs: &[dto::Job]| {
            gravest(None, accounts, &[], jobs, &names)
                .map(|it| (format!("{} {}", it.what, it.then), it.fix))
        };
        // Dit même quand la relève, elle, a réussi pour les autres comptes.
        for state in ["failed", "done"] {
            let jobs = [told(5, state, &[(1, "read"), (2, "password")])];
            let expected = "Compte 2 : mot de passe refusé. Rien n'arrive plus.";
            assert_eq!(
                said(&two, &jobs),
                Some((expected.to_owned(), Fix::Accounts)),
                "{state}"
            );
        }
        let jobs = [told(5, "failed", &[(2, "access")])];
        let (what, fix) = said(&two, &jobs).unwrap_or_else(|| panic!("rien n'est dit"));
        assert!(
            what.contains("accès pas autorisé") && fix == Fix::Accounts,
            "{what}"
        );
        // Deux raisons ne se confondent pas ; la même se compte.
        for (other, expected) in [
            ("access", "Compte 1 : mot de passe refusé."),
            (
                "password",
                "Compte 1 et un autre compte : mot de passe refusé.",
            ),
        ] {
            let jobs = [told(5, "failed", &[(1, "password"), (2, other)])];
            let (what, _) = said(&two, &jobs).unwrap_or_else(|| panic!("rien n'est dit"));
            assert!(what.starts_with(expected), "{what}");
        }
        // Un serveur dont l'identité ne se vérifie pas n'est ni une coupure ni un mauvais mot de passe.
        let jobs = [told(5, "done", &[(1, "read"), (2, "insecure")])];
        let expected = "Compte 2 : connexion sécurisée impossible. Rien n'arrive plus.";
        assert_eq!(
            said(&two, &jobs),
            Some((expected.to_owned(), Fix::Accounts))
        );
        // Une coupure n'accuse aucun mot de passe.
        let jobs = [told(5, "failed", &[(1, "network"), (2, "network")])];
        let (what, _) = said(&two, &jobs).unwrap_or_else(|| panic!("rien n'est dit"));
        assert!(what.contains("connexion à Internet"), "{what}");
        assert!(!what.contains("mot de passe"), "{what}");
    }

    #[test]
    fn what_is_not_known_is_not_said() {
        let names = Names::default();
        let one = [account(1)];
        let what = |accounts: &[dto::Account], jobs: &[dto::Job]| {
            gravest(None, accounts, &[], jobs, &names).map(|it| format!("{} {}", it.what, it.then))
        };
        let failed = "La dernière relève du courrier a échoué. ";
        // Un service d'avant ne dit pas pourquoi : sa phrase ne se devine pas.
        let mut old = sync(5, "failed");
        old.message = Some("mot de passe refusé, connexion à Internet".to_owned());
        assert_eq!(what(&one, &[old]).as_deref(), Some(failed));
        // Une raison d'un service plus récent, ou deux raisons à la fois.
        for fates in [&[(1, "neuf")][..], &[(1, "network"), (2, "other")]] {
            let jobs = [told(5, "failed", fates)];
            assert_eq!(what(&one, &jobs).as_deref(), Some(failed));
        }
        // Relevé depuis, en pause, ou oublié : ce n'est plus un problème.
        let refused = told(5, "done", &[(1, "password")]);
        let since = [told(6, "done", &[(1, "read")]), refused.clone()];
        assert_eq!(what(&one, &since), None);
        // Le contrôle : une relève d'un **autre** compte n'efface rien.
        let other = [told(6, "done", &[(2, "read")]), refused.clone()];
        assert!(what(&one, &other).is_some_and(|it| it.contains("refusé")));
        // Une coupure non plus : le mot de passe n'a pas été réessayé.
        let cut = [told(6, "failed", &[(1, "network")]), refused.clone()];
        assert!(what(&one, &cut).is_some_and(|it| it.contains("refusé")));
        let paused = dto::Account {
            enabled: false,
            ..account(1)
        };
        assert_eq!(what(&[paused], std::slice::from_ref(&refused)), None);
        assert_eq!(what(&[account(3)], &[refused]), None);
    }

    #[test]
    fn a_choice_or_an_old_failure_is_not_a_problem() {
        let paused = AccountDetail {
            enabled: false,
            ..detail(1, "password", false)
        };
        let names = Names::default();
        assert_eq!(gravest(None, &[], &[paused], &[], &names), None);
        // Un compte importé.
        assert_eq!(
            gravest(None, &[], &[detail(1, "", false)], &[], &names),
            None
        );
        // Réussie depuis, ou en train de recommencer.
        let jobs = [sync(5, "done"), sync(4, "failed")];
        assert_eq!(gravest(None, &[], &[], &jobs, &names), None);
        let jobs = [sync(6, "running"), sync(5, "failed")];
        let said = gravest(None, &[], &[], &jobs, &names).map(|it| it.fix);
        assert_eq!(said, Some(Fix::Activity), "elle n'a pas encore réussi");
    }
}
