//! Ce que le service dit, sans ce qui s'adresse à un terminal.
//!
//! Le service parle aussi à l'outil en ligne de commande : ses phrases citent `mail …`. Personne
//! n'ouvre un terminal depuis une fenêtre — l'application se lance du menu Démarrer, et `mail` n'est
//! dans le `PATH` de personne. La commande est donc retirée **à l'arrivée de la réponse**, une fois,
//! et pas à chacun des endroits qui l'afficheraient.

use mailapi::dto;

use crate::worker::Reply;

/// Ce que l'application dit quand le modèle de la recherche par le sens manque. Elle ne sait pas
/// l'installer, donc elle n'annonce que le fait.
const NOT_INSTALLED: &str =
    "La recherche par le sens n'est pas installée. Les résultats viennent des mots.";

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
    if said.contains("`mail ") {
        *said = words(said);
    }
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
        | Reply::AccountWritten { said: message, .. } => soften(message),
        Reply::Jobs(jobs) => jobs
            .iter_mut()
            .filter_map(|it| it.message.as_mut())
            .for_each(soften),
        Reply::Outbox(outbox) => outbox
            .iter_mut()
            .filter_map(|it| it.last_error.as_mut())
            .for_each(soften),
        Reply::Hello(hello) => {
            if let Some(said) = &mut hello.semantic {
                meaning(said);
            }
        }
        Reply::SemanticStatus(Some(said)) => meaning(said),
        Reply::Search { results, .. } => {
            if let Some(said) = &mut results.semantic {
                meaning(said);
            }
        }
        _ => {}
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
