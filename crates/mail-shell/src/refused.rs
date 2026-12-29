//! Un envoi refusé : le corriger, le renvoyer tel quel, ou le jeter.
//!
//! La phrase d'un refus dit quoi faire — « vérifiez l'adresse » —, et aucun bouton ne le permettait :
//! la ligne restait dans la file pour toujours. Le service tranche (`mailcore::store::refused`) : rien
//! n'est perdu quand il ne répond pas, le message est dans la file **ou** dans les brouillons.

use mailapi::dto;
use mailapi::method as m;
use serde_json::{Value, json};

use crate::worker::Outcome;

/// Le service ne connaît pas ce geste.
pub const OUTDATED: &str = "Le service mailcore est trop ancien pour ce geste : mettez-le à jour. Le \
                            message reste dans « Boîte d'envoi ».";

/// Le service ne l'a pas relu en entier : la file garde la seule copie complète.
pub const UNREADABLE: &str = "Ce message n'a pas pu être relu en entier : il reste dans « Boîte \
                              d'envoi », et rien n'a été rangé dans les brouillons.";

/// Quelqu'un d'autre l'a renvoyé, corrigé ou jeté.
pub const NO_LONGER: &str = "Ce message n'attend plus d'être corrigé : il a déjà été renvoyé, corrigé \
                             ou jeté, peut-être depuis un autre poste.";

/// La réponse manque ou ne se lit pas.
const WHERE: &str = "Regardez dans les brouillons et dans « Boîte d'envoi » : le message est dans \
                     l'un des deux.";

/// Ce que l'interface demande, pour une ligne de la file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Le rendre en brouillon.
    Reopen(i64),
    /// Le jeter.
    Discard(i64),
}

/// Ce que le service a répondu.
#[derive(Debug)]
pub enum Answer {
    /// Il est dans les brouillons, et plus dans la file. `None` : rangé, pas relu.
    Reopened {
        id: i64,
        draft: Option<Box<dto::Draft>>,
    },
    /// Jeté.
    Discarded,
    /// Rien n'a changé, et voici pourquoi.
    Unchanged(&'static str),
    /// Un échec. `transport` : le service n'a pas répondu.
    Failed { message: String, transport: bool },
}

impl Ask {
    /// La méthode et ses paramètres.
    pub(crate) fn call(self) -> (&'static str, Value) {
        match self {
            Self::Reopen(id) => (m::OUTBOX_REOPEN, json!({"id": id})),
            Self::Discard(id) => (m::OUTBOX_DISCARD, json!({"id": id})),
        }
    }

    /// Traduit ce que le service a répondu.
    pub(crate) fn answer(self, outcome: Outcome) -> Answer {
        // Un message jeté n'est nulle part : la phrase ne promet que ce qui est vrai.
        let look = match self {
            Self::Reopen(_) => WHERE,
            Self::Discard(_) => "Regardez dans « Boîte d'envoi » si le message y est encore.",
        };
        match outcome {
            Outcome::Done(value) => self.decode(value).unwrap_or_else(|_| Answer::Failed {
                message: format!("{}. {look}", crate::filing::UNREAD),
                transport: false,
            }),
            Outcome::Unknown(_) => Answer::Unchanged(OUTDATED),
            Outcome::Refused(message) => Answer::Failed {
                message,
                transport: false,
            },
            Outcome::Down(message) => Answer::Failed {
                message: format!("{message}. {look}"),
                transport: true,
            },
        }
    }

    fn decode(self, value: Value) -> serde_json::Result<Answer> {
        #[derive(serde::Deserialize)]
        struct Reopened {
            reopened: bool,
            draft: Option<Box<dto::Draft>>,
            unreadable: bool,
        }
        #[derive(serde::Deserialize)]
        struct Discarded {
            discarded: bool,
        }
        Ok(match self {
            Self::Reopen(id) => match serde_json::from_value(value)? {
                Reopened {
                    reopened: true,
                    draft,
                    ..
                } => Answer::Reopened { id, draft },
                Reopened {
                    unreadable: true, ..
                } => Answer::Unchanged(UNREADABLE),
                Reopened { .. } => Answer::Unchanged(NO_LONGER),
            },
            Self::Discard(_) => match serde_json::from_value(value)? {
                Discarded { discarded: true } => Answer::Discarded,
                Discarded { discarded: false } => Answer::Unchanged(NO_LONGER),
            },
        })
    }
}

/// Vrai si cette ligne se corrige ou se jette : un envoi **refusé**, et rien d'autre. Les autres états
/// sont peut-être partis, ou partiront.
#[must_use]
pub fn is_refused(line: &dto::Outgoing) -> bool {
    line.state == "failed" && !line.doubtful && !line.in_flight
}

/// Ce que l'écran retient entre deux images.
#[derive(Debug, Default)]
pub struct Desk {
    /// Un geste est parti, sa réponse n'est pas là : un second serait refusé pour rien.
    pub asked: bool,
    /// La ligne dont « Jeter » attend confirmation.
    discarding: Option<i64>,
}

/// Le geste choisi sur une ligne refusée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Ask(Ask),
    Resend(i64),
}

impl Desk {
    /// Les gestes d'un envoi refusé, sous sa phrase.
    pub fn gestures(&mut self, ui: &mut egui::Ui, line: &dto::Outgoing) -> Option<Choice> {
        if !is_refused(line) {
            return None;
        }
        let mut chosen = None;
        ui.horizontal_wrapped(|ui| {
            ui.add_space(12.0);
            ui.add_enabled_ui(!self.asked, |ui| {
                if self.discarding == Some(line.id) {
                    ui.label("Jeter ce message ? Il ne sera gardé nulle part.");
                    if crate::settle::button(ui, ("jeter-envoi", line.id), "Jeter le message") {
                        self.discarding = None;
                        chosen = Some(Choice::Ask(Ask::Discard(line.id)));
                    }
                    if ui.button("Le garder").clicked() {
                        self.discarding = None;
                    }
                    return;
                }
                if ui
                    .button("Corriger")
                    .on_hover_text("Rouvre le message, avec ses pièces jointes.")
                    .clicked()
                {
                    chosen = Some(Choice::Ask(Ask::Reopen(line.id)));
                }
                if line.resendable
                    && ui
                        .button("Renvoyer tel quel")
                        .on_hover_text(
                            "Le serveur n'a pas pris le message : le renvoyer ne peut pas faire de \
                             doublon. Il repart en file, le compteur de tentatives remis à zéro.",
                        )
                        .clicked()
                {
                    chosen = Some(Choice::Resend(line.id));
                }
                if ui.button("Jeter").clicked() {
                    self.discarding = Some(line.id);
                }
            });
        });
        if matches!(chosen, Some(Choice::Ask(_))) {
            self.asked = true;
        }
        chosen
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::settle::tests::{Screen, click_through, settled};

    fn line(state: &str, resendable: bool) -> dto::Outgoing {
        serde_json::from_value(json!({
            "id": 3, "account": 1, "sender": "", "recipients": ["b@exemple.invalid"],
            "state": state, "doubtful": state == "committing", "attempts": 1, "queued_at": 0,
            "last_error": null, "resendable": resendable,
        }))
        .unwrap()
    }

    #[test]
    fn only_a_refused_line_is_corrected_or_thrown_away() {
        for state in [
            "queued",
            "sending",
            "committing",
            "sent",
            dto::PREPARING,
            "?",
        ] {
            assert!(!is_refused(&line(state, false)), "{state}");
        }
        assert!(is_refused(&line("failed", false)));
        assert!(is_refused(&line("failed", true)));
    }

    #[test]
    fn throwing_away_is_confirmed_and_correcting_is_not() {
        let run = |path: &[&str]| {
            let (mut desk, mut chosen) = (Desk::default(), Vec::new());
            let line = line("failed", true);
            let mut screen = Screen::new();
            click_through(&mut screen, path, |ui| {
                chosen.extend(desk.gestures(ui, &line));
            });
            let shown = settled(&mut screen, |ui| {
                desk.gestures(ui, &line);
            });
            let shown: Vec<String> = shown.into_iter().map(|it| it.0).collect();
            (chosen, shown)
        };
        let correct = Choice::Ask(Ask::Reopen(3));
        assert_eq!(run(&["Corriger"]).0, [correct]);
        assert_eq!(
            run(&["Corriger", "Corriger"]).0,
            [correct],
            "une seule fois"
        );
        assert_eq!(run(&["Renvoyer tel quel"]).0, [Choice::Resend(3)]);
        let (chosen, shown) = run(&["Jeter"]);
        assert!(chosen.is_empty(), "{chosen:?}");
        assert!(shown.iter().any(|it| it == "Jeter le message"), "{shown:?}");
        let (chosen, shown) = run(&["Jeter", "Le garder"]);
        assert!(chosen.is_empty() && shown.iter().any(|it| it == "Corriger"));
        let discard = Choice::Ask(Ask::Discard(3));
        assert_eq!(run(&["Jeter", "Jeter le message"]).0, [discard]);
    }

    #[test]
    fn every_answer_says_where_the_message_is() {
        let unknown = || Outcome::Unknown("méthode inconnue".to_owned());
        for ask in [Ask::Reopen(3), Ask::Discard(3)] {
            assert!(matches!(ask.answer(unknown()), Answer::Unchanged(OUTDATED)));
            let Answer::Failed { message, transport } = ask.answer(Outcome::Done(json!({"x": 1})))
            else {
                panic!("une réponse illisible n'est pas un succès");
            };
            assert!(
                !transport && message.contains("« Boîte d'envoi »"),
                "{message}"
            );
            let down = ask.answer(Outcome::Down("injoignable".to_owned()));
            let Answer::Failed { message, transport } = down else {
                panic!("une panne n'est pas un succès");
            };
            assert!(
                transport && message.contains("« Boîte d'envoi »"),
                "{message}"
            );
        }
        let said = |reopened, unreadable| {
            let value = json!({"reopened": reopened, "draft": null, "unreadable": unreadable});
            Ask::Reopen(3).answer(Outcome::Done(value))
        };
        assert!(matches!(
            said(true, false),
            Answer::Reopened { id: 3, draft: None }
        ));
        assert!(matches!(said(false, true), Answer::Unchanged(UNREADABLE)));
        assert!(matches!(said(false, false), Answer::Unchanged(NO_LONGER)));
        let discarded = |it: bool| Ask::Discard(3).answer(Outcome::Done(json!({"discarded": it})));
        assert!(matches!(discarded(true), Answer::Discarded));
        assert!(matches!(discarded(false), Answer::Unchanged(NO_LONGER)));
    }
}
