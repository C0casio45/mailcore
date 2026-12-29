//! Ce que le service dit, sans ce qui s'adresse à un terminal.
//!
//! Le service parle aussi à l'outil en ligne de commande : ses phrases citent `mail …`. Personne
//! n'ouvre un terminal depuis une fenêtre — l'application se lance du menu Démarrer, et `mail` n'est
//! dans le `PATH` de personne. La commande est donc retirée **à l'arrivée de la réponse**, une fois,
//! et pas à chacun des endroits qui l'afficheraient.

use mailapi::dto;

use crate::filing::Answer;
use crate::worker::Reply;

/// Ce que l'application dit quand le modèle de la recherche par le sens manque. Elle ne sait pas
/// l'installer, donc elle n'annonce que le fait.
const NOT_INSTALLED: &str =
    "La recherche par le sens n'est pas installée. Les résultats viennent des mots.";

/// Ce que `mailapi::client` dit d'un jeton refusé, et ce que l'écran en dit.
const REFUSED: &str = "le démon refuse le jeton";
const NO_ACCESS: &str = "Le service mailcore refuse cet ordinateur. La personne qui l'a installé peut \
                         redonner l'accès.";

/// La phrase, sans la proposition qui cite une commande.
#[must_use]
pub fn words(said: &str) -> String {
    let mut left = said.to_owned();
    while let Some(at) = left.find("`mail ") {
        let before = &left[..at];
        // Là où commence ce qui parle de la commande.
        let cut = [" — ", " : ", " (", ", ", ". ", "\n"]
            .iter()
            .filter_map(|it| before.rfind(it).map(|found| (found, *it)))
            .max_by_key(|it| it.0);
        // Et là où ça finit : la phrase d'après n'y est pour rien.
        let command = left[at + 1..].find('`').map(|it| at + 1 + it + 1);
        let rest = command.map_or("", |it| &left[it..]);
        let next = rest.find(". ").map_or("", |it| &rest[it + 1..]);
        let kept = match cut {
            Some((found, ". ")) => &before[..=found],
            Some((found, _)) => &before[..found],
            None => "",
        };
        let kept = kept.trim_end();
        let dot = if kept.is_empty() || kept.ends_with(['.', '!', '?']) {
            ""
        } else {
            "."
        };
        left = format!("{kept}{dot}{next}").trim().to_owned();
    }
    left
}

fn soften(said: &mut String) {
    if said.contains(REFUSED) {
        NO_ACCESS.clone_into(said);
    }
    if said.contains("`mail ") {
        *said = words(said);
    }
}

fn job(it: &mut dto::Job) {
    let filter = it.filter.as_mut().and_then(|it| it.last_refusal.as_mut());
    it.message.iter_mut().chain(filter).for_each(soften);
}

fn meaning(said: &mut dto::Semantic) {
    said.gesture = None;
    if said.state == dto::SemanticState::ModelAbsent {
        NOT_INSTALLED.clone_into(&mut said.sentence);
    }
    soften(&mut said.sentence);
}

/// La réponse, telle que l'écran peut la montrer.
#[must_use]
pub fn reply(mut it: Reply) -> Reply {
    match &mut it {
        Reply::Failed { message, .. }
        | Reply::OpenFailed { message, .. }
        | Reply::AttachFailed { message, .. }
        | Reply::SaveFailed { message, .. }
        | Reply::DraftKept { message, .. }
        | Reply::MoreLost { message, .. }
        | Reply::Moves(Answer::Failed { message, .. })
        | Reply::Refused(crate::refused::Answer::Failed { message, .. })
        | Reply::AccountWritten { said: message, .. } => soften(message),
        Reply::Jobs(jobs) => jobs.iter_mut().for_each(job),
        Reply::Outbox(outbox) => outbox
            .iter_mut()
            .filter_map(|it| it.last_error.as_mut())
            .for_each(soften),
        Reply::Hello(hello) => {
            if let Some(said) = &mut hello.semantic {
                meaning(said);
            }
        }
        Reply::FilterJob { job: it, .. } => job(it),
        Reply::SemanticStatus(Some(said)) => meaning(said),
        Reply::Search { results, .. } => {
            if let Some(said) = &mut results.semantic {
                meaning(said);
            }
        }
        // **Pas de `_`** : une réponse nouvelle qui porte une phrase doit passer par ici, et une
        // branche muette la laisserait à l'écran avec sa commande. Du courrier, lui, ne se touche
        // pas : un message qui cite `mail` se lit tel qu'il a été écrit.
        Reply::Bootstrap { .. }
        | Reply::Folders(_)
        | Reply::Page { .. }
        | Reply::Open { .. }
        | Reply::Thread { .. }
        | Reply::Sources(_)
        | Reply::SemanticStatus(None)
        | Reply::Accounts(_)
        | Reply::Attached { .. }
        | Reply::Complete { .. }
        | Reply::Source { .. }
        | Reply::AccountsDetail(_)
        | Reply::KnownAccounts(_)
        | Reply::ConsentUrl(_)
        | Reply::Moves(_)
        | Reply::Refused(_)
        | Reply::Drafts { .. }
        | Reply::Saved { .. }
        | Reply::DraftDeleted { .. }
        | Reply::Filters { .. }
        | Reply::FilterSaved(_)
        | Reply::FilterDeleted { .. }
        | Reply::Signature { .. }
        | Reply::Queued(_)
        | Reply::Cancelled { .. }
        | Reply::CancelGone { .. }
        | Reply::Acknowledged
        | Reply::Started
        | Reply::Changed
        | Reply::Online
        | Reply::Unsure { .. }
        | Reply::HomeUnknown
        | Reply::HomeKnown => {}
    }
    it
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_leaves_with_its_clause_and_nothing_else() {
        for (said, left) in [
            (
                "Reconfigurez le compte — `mail account submission`.",
                "Reconfigurez le compte.",
            ),
            (
                "le démon refuse le jeton : `mail daemon login` en dépose un autre",
                "le démon refuse le jeton.",
            ),
            (
                "Le message attend. `mail doctor` dit ce qui ne va pas.",
                "Le message attend.",
            ),
            (
                "Compte illisible. `mail doctor` dit pourquoi. Le message attend.",
                "Compte illisible. Le message attend.",
            ),
            (
                "aucun secret pour ce compte sur imap.exemple.invalid — utiliser `mail account add`",
                "aucun secret pour ce compte sur imap.exemple.invalid.",
            ),
            ("`mail doctor`", ""),
            ("une citation qui ne se ferme pas `mail doctor", ""),
        ] {
            assert_eq!(words(said), left, "{said}");
        }
        // Le contrôle : une phrase sans commande ne bouge pas, « mail » compris.
        for said in ["Le serveur mail a refusé : boîte pleine.", "Voir `INBOX`."] {
            assert_eq!(words(said), said);
        }
    }

    /// Ce qui reste d'un refus, une fois la commande retirée, est une phrase entière.
    #[test]
    fn a_refused_password_still_says_what_to_do_without_a_terminal() {
        let said = words(&mailsmtp::Refusal::Authentication.advice(false));
        assert!(said.contains("Paramètres → Comptes"), "{said}");
        assert!(said.ends_with("Puis renvoyez le message."), "{said}");
        assert!(!said.contains("mail "), "{said}");
    }

    /// Un brouillon qui reste se dit sans commande, comme le reste.
    #[test]
    fn a_draft_that_stays_is_said_without_a_terminal() {
        let kept = Reply::DraftKept {
            id: 1,
            message: "store illisible — `mail doctor`".to_owned(),
            transport: false,
        };
        let Reply::DraftKept { message, .. } = reply(kept) else {
            unreachable!()
        };
        assert_eq!(message, "store illisible.");
    }

    #[test]
    fn a_refused_access_is_said_without_a_terminal() {
        let shown = |said: &str| {
            let mut said = said.to_owned();
            soften(&mut said);
            said
        };
        let refused = "le démon refuse le jeton : `mail daemon login` en dépose un autre";
        assert_eq!(shown(refused), NO_ACCESS);
        let other = "le serveur refuse le mot de passe";
        assert_eq!(shown(other), other);
    }

    #[test]
    fn a_missing_model_is_said_without_a_gesture() {
        let semantic = |state| {
            Some(Box::new(dto::Semantic {
                state,
                sentence: "Une phrase.".to_owned(),
                gesture: Some("mail model install".to_owned()),
                attachments: None,
            }))
        };
        for (state, expected) in [
            (dto::SemanticState::ModelAbsent, NOT_INSTALLED),
            (dto::SemanticState::NeedsPass, "Une phrase."),
        ] {
            let Reply::SemanticStatus(Some(said)) = reply(Reply::SemanticStatus(semantic(state)))
            else {
                unreachable!()
            };
            assert_eq!(said.sentence, expected);
            assert_eq!(said.gesture, None);
        }
    }
}
