//! Ce que devient le message qu'on vient d'envoyer, dit au bas de la fenêtre.
//!
//! La phrase suit la ligne de la file, telle que le service la rend. Écrite une fois à la mise en
//! file, elle promettait encore « dans 10 s », avec « Annuler l'envoi », bien après le départ.
//!
//! **« Parti » ne se dit que sur l'état `sent`.** Une ligne absente ne prouve rien : elle a pu être
//! annulée d'un autre poste.

use std::time::{Duration, Instant};

use eframe::egui;

use super::Shell;
use super::moving::Offer;
use crate::theme::Tone;

/// Où en est la ligne.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// En file. `again` : une tentative a déjà échoué, le service recommencera. `said` : la file dit
    /// pourquoi.
    Waiting { again: bool, said: bool },
    /// En file, mis de côté sans avoir été essayé : son compte est à réparer.
    Held,
    /// Un remettant l'a prise.
    Going,
    /// Le service a renoncé.
    Failed,
    /// Personne ne sait si elle est partie.
    Doubtful,
}

/// En file, et mis de côté avant toute tentative : il manque un secret ou un serveur d'envoi.
fn is_held(line: &mailapi::dto::Outgoing) -> bool {
    line.state == "queued" && line.attempts == 0 && line.last_error.is_some()
}

/// Qui remet les messages, donc jusqu'à quand la file se vide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SentWhile {
    /// Cette application : fermée, le message attend le prochain lancement.
    Open,
    /// Un service ailleurs.
    Always,
}

impl SentWhile {
    /// Après une virgule.
    pub(super) const fn clause(self) -> &'static str {
        match self {
            Self::Open => "si mailcore reste ouvert",
            Self::Always => "même si vous fermez mailcore",
        }
    }

    /// La fin d'une phrase qui vient de dire quand.
    const fn end(self) -> &'static str {
        match self {
            Self::Open => ". Laissez mailcore ouvert jusque-là.",
            Self::Always => ", même si vous fermez mailcore.",
        }
    }
}

/// Le message dont parle la phrase du bas.
#[derive(Debug)]
pub(super) struct Leaving {
    id: i64,
    /// Quand le service pourra le prendre. Compté **ici** depuis sa réponse : l'horloge d'un démon
    /// distant n'est pas la nôtre.
    until: Instant,
    /// Le début de la phrase, tant qu'il est en file.
    queued: String,
    stage: Stage,
    /// La file l'a montré au moins une fois. Une liste lue avant l'envoi ne l'a pas encore.
    seen: bool,
    /// Ce qui est écrit au bas : une autre phrase, venue par-dessus, ne se remplace pas.
    written: String,
    /// Un brouillon gardé entre-temps, qui se dira après.
    draft: Option<(i64, Option<i64>)>,
}

impl Leaving {
    /// Le brouillon gardé attend-il que cette phrase ait servi ?
    fn is_under_way(&self) -> bool {
        matches!(
            self.stage,
            Stage::Waiting { .. } | Stage::Held | Stage::Going
        )
    }

    /// Vrai si la file en dit plus que la phrase : le bouton qui y mène a un sens.
    fn is_explained(&self) -> bool {
        match self.stage {
            Stage::Waiting { said, .. } => said,
            Stage::Going => false,
            Stage::Held | Stage::Failed | Stage::Doubtful => true,
        }
    }

    /// Les secondes qui restent, arrondies au-dessus : « 0 s » ne s'affiche pas.
    fn seconds(&self) -> u64 {
        let left = self.until.saturating_duration_since(Instant::now());
        left.as_secs() + u64::from(left.subsec_nanos() > 0)
    }

    fn phrase(&self, sent_while: SentWhile) -> (Tone, String) {
        match self.stage {
            Stage::Held => (
                Tone::Attention,
                "Message pas encore parti : « Boîte d'envoi » dit pourquoi.".to_owned(),
            ),
            Stage::Waiting { again: true, .. } => (
                Tone::Attention,
                format!(
                    "Message pas encore parti. Nouvel essai automatique, {}.",
                    sent_while.clause()
                ),
            ),
            Stage::Waiting { again: false, .. } => {
                let when = match self.seconds() {
                    0 => "dès que possible".to_owned(),
                    left => format!("dans {left} s"),
                };
                (
                    Tone::Done,
                    format!("{} Il partira {when}{}", self.queued, sent_while.end()),
                )
            }
            Stage::Going => (Tone::Done, "Message en cours d'envoi…".to_owned()),
            Stage::Failed => (
                Tone::Attention,
                "Message non envoyé : « Boîte d'envoi » dit pourquoi.".to_owned(),
            ),
            Stage::Doubtful => (
                Tone::Attention,
                "On ne sait pas si le message est parti : voyez « Boîte d'envoi ».".to_owned(),
            ),
        }
    }
}

impl Shell {
    /// Le message est en file : la phrase le dit, et le suivra. `hold` vient du service : l'écrire
    /// en dur ferait mentir l'interface le jour où il change.
    pub(super) fn is_leaving(&mut self, id: i64, hold: i64, queued: String) {
        let hold = Duration::from_secs(u64::try_from(hold).unwrap_or(0));
        let leaving = Leaving {
            id,
            until: Instant::now() + hold,
            queued,
            stage: Stage::Waiting {
                again: false,
                said: false,
            },
            seen: false,
            written: String::new(),
            draft: None,
        };
        let (tone, said) = leaving.phrase(self.sent_while());
        self.say(tone, said.clone());
        self.cancellable = (!hold.is_zero()).then_some(id);
        self.leaving = Some(Leaving {
            written: said,
            ..leaving
        });
    }

    /// Combien de messages attendent dans la file que **cette application** les remette. Fermée, ils
    /// attendraient son prochain lancement. Zéro devant un service distant : il les remet sans nous.
    ///
    /// Une ligne prise par le facteur ne compte pas : l'arrêt attend la fin de sa remise. Ni une ligne
    /// dont le compte est à réparer : rester ouvert ne la ferait pas partir.
    pub(super) fn waiting_here(&self) -> usize {
        if self.worker.is_remote() {
            return 0;
        }
        let waits =
            |it: &&mailapi::dto::Outgoing| it.state == "queued" && !it.in_flight && !is_held(it);
        // À peine mis en file, il n'est pas encore dans la liste relue.
        let fresh = self.leaving.as_ref().is_some_and(|it| {
            it.is_under_way()
                && it.stage != Stage::Going
                && !self.outbox.iter().any(|line| line.id == it.id)
        });
        self.outbox.iter().filter(waits).count() + usize::from(fresh)
    }

    /// La file vient d'être relue.
    pub(super) fn follow_leaving(&mut self) {
        // L'annulation demandée répondra elle-même, et son bouton ne revient pas d'ici là.
        if self.flight.is_cancelling() {
            return;
        }
        let Some(leaving) = self.leaving.as_mut() else {
            return;
        };
        let id = leaving.id;
        let Some(line) = self.outbox.iter().find(|it| it.id == id) else {
            if leaving.seen {
                self.has_left(None);
            }
            return;
        };
        leaving.seen = true;
        leaving.stage = match line.state.as_str() {
            "sent" => {
                self.has_left(Some("Message parti."));
                return;
            }
            "failed" => Stage::Failed,
            _ if line.in_flight => Stage::Going,
            _ if line.doubtful => Stage::Doubtful,
            // Mis de côté avant toute tentative : rien ne partira tant que le compte n'est pas réparé,
            // et « il partira » était faux.
            "queued" if is_held(line) => Stage::Held,
            "queued" => Stage::Waiting {
                again: line.attempts > 0,
                said: line.last_error.is_some(),
            },
            "sending" => Stage::Going,
            // Un état d'un service plus récent : on garde ce qu'on savait.
            _ => return,
        };
        self.cancellable = (line.state == "queued" && !line.in_flight).then_some(id);
        self.write_leaving();
    }

    /// La ligne n'a plus rien à dire. `said` : seulement ce que le service a confirmé.
    fn has_left(&mut self, said: Option<&str>) {
        self.cancellable = None;
        let Some(leaving) = self.leaving.take() else {
            return;
        };
        if !self.shows(&leaving) {
            return;
        }
        // Rouvert entre-temps, il n'est plus à reprendre.
        let draft = leaving
            .draft
            .filter(|&(id, _)| self.compose.as_ref().and_then(|it| it.draft) != Some(id));
        let kept = draft.map(|_| "Brouillon gardé.");
        let all: Vec<_> = said.into_iter().chain(kept).collect();
        if all.is_empty() {
            self.status = None;
            self.offer = None;
            return;
        }
        self.say(Tone::Done, all.join(" "));
        self.offer = draft.map(|(id, under)| Offer::Draft { id, under });
    }

    fn shows(&self, leaving: &Leaving) -> bool {
        self.status
            .as_ref()
            .is_some_and(|(_, said)| *said == leaving.written)
    }

    /// Récrit la phrase d'après l'étape et l'heure, si c'est encore elle qui est au bas.
    fn write_leaving(&mut self) {
        let sent_while = self.sent_while();
        let Some(mut leaving) = self.leaving.take() else {
            return;
        };
        if self.shows(&leaving) {
            let (tone, said) = leaving.phrase(sent_while);
            leaving.written.clone_from(&said);
            self.status = Some((tone, said));
            self.offer = leaving.is_explained().then_some(Offer::Outbox);
        }
        self.leaving = Some(leaving);
    }

    /// Le compte à rebours, à chaque image. Une phrase effacée n'est plus suivie.
    pub(super) fn count_down(&mut self, ctx: &egui::Context) {
        if self.status.is_none() {
            self.leaving = None;
            self.cancellable = None;
        }
        let Some(leaving) = &self.leaving else {
            return;
        };
        if !matches!(leaving.stage, Stage::Waiting { again: false, .. })
            || self.flight.is_cancelling()
        {
            return;
        }
        let left = leaving.until.saturating_duration_since(Instant::now());
        self.write_leaving();
        if !left.is_zero() {
            // Au prochain chiffre, pas avant : rien d'autre ne bouge.
            let next = Duration::from_nanos(u64::from(left.subsec_nanos()));
            ctx.request_repaint_after(next.max(Duration::from_millis(20)));
        }
    }

    /// Un brouillon est gardé pendant que le message part : vrai si la phrase attendra son tour.
    pub(super) fn waits_to_say_kept(&mut self, id: i64, under: Option<i64>) -> bool {
        match self.leaving.as_mut() {
            Some(leaving) if leaving.is_under_way() => {
                leaving.draft = Some((id, under));
                true
            }
            _ => false,
        }
    }

    /// Ce brouillon n'existe plus : ne pas le dire gardé.
    pub(super) fn forget_kept(&mut self, id: i64) {
        if let Some(leaving) = self.leaving.as_mut() {
            leaving.draft.take_if(|(it, _)| *it == id);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use mailapi::dto;

    use super::super::answers::{Played, written};
    use super::*;
    use crate::worker::{Reply, Request};

    fn line(state: &str) -> dto::Outgoing {
        serde_json::from_value(serde_json::json!({
            "id": 3, "account": 1, "sender": "a@exemple.fr", "recipients": ["b@exemple.fr"],
            "state": state, "doubtful": state == "committing", "attempts": 0, "queued_at": 1,
            "last_error": null, "resendable": false,
        }))
        .unwrap()
    }

    fn queued() -> Played {
        let mut it = Played::new();
        let window = it.shell.flight.open();
        it.shell.flight.send(window, None);
        it.say(Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: vec!["b@exemple.fr".to_owned()],
            hold: 10,
        })));
        it
    }

    /// Ce que le bas dit, et s'il propose d'annuler.
    fn bottom(it: &mut Played) -> (String, bool) {
        it.shell.fade_status(&egui::Context::default());
        let said = it.shell.status.clone().map_or(String::new(), |it| it.1);
        (said, it.shell.cancellable.is_some())
    }

    fn now(it: &mut Played, line: dto::Outgoing) -> (String, bool) {
        it.say(Reply::Outbox(vec![line]));
        bottom(it)
    }

    fn sooner(it: &mut Played, seconds: u64) {
        let leaving = it.shell.leaving.as_mut().unwrap();
        leaving.until = leaving
            .until
            .checked_sub(Duration::from_secs(seconds))
            .unwrap();
    }

    #[test]
    fn a_waiting_message_counts_the_real_time_left() {
        let mut it = queued();
        // Une liste lue avant l'envoi ne l'a pas : ce n'est pas un départ.
        it.say(Reply::Outbox(Vec::new()));
        let (said, cancels) = bottom(&mut it);
        assert!(said.contains("dans 10 s") && cancels, "{said}");
        sooner(&mut it, 6);
        let (said, cancels) = now(&mut it, line("queued"));
        assert!(said.contains("dans 4 s") && cancels, "{said}");
        // Le chiffre avance sans que le service ait parlé.
        sooner(&mut it, 2);
        assert!(bottom(&mut it).0.contains("dans 2 s"));
        // Le délai passé n'est pas un départ.
        sooner(&mut it, 9);
        let (said, cancels) = bottom(&mut it);
        assert!(said.contains("dès que possible") && cancels, "{said}");
        // Une tentative ratée, que le service refera : ni « parti », ni perdu.
        let mut again = line("queued");
        again.attempts = 1;
        let (said, cancels) = now(&mut it, again);
        assert!(said.contains("pas encore parti") && cancels, "{said}");
    }

    /// Le compte est à réparer : aucune tentative ne se compte, et « il partira » était faux.
    #[test]
    fn a_message_held_by_its_account_is_not_said_to_be_leaving() {
        let mut it = queued();
        sooner(&mut it, 10);
        let mut held = line("queued");
        held.last_error = Some("Le mot de passe de ce compte manque.".to_owned());
        let (said, cancels) = now(&mut it, held);
        assert!(!said.contains("Il partira"), "{said}");
        assert!(said.contains("pas encore parti") && cancels, "{said}");
        assert!(said.contains("« Boîte d'envoi » dit pourquoi"), "{said}");
        assert_eq!(it.shell.offer, Some(Offer::Outbox));
        // Une panne qui se réessaie dit aussi où est sa raison.
        let mut again = line("queued");
        (again.attempts, again.last_error) = (1, Some("Pas de réseau.".to_owned()));
        assert!(now(&mut it, again).0.contains("Nouvel essai automatique"));
        assert_eq!(it.shell.offer, Some(Offer::Outbox));
        // Réparé : il repart, et la phrase aussi.
        let said = now(&mut it, line("queued")).0;
        assert!(said.contains("Il partira"), "{said}");
        assert_eq!(it.shell.offer, None);
    }

    #[test]
    fn a_message_being_sent_is_no_longer_cancellable() {
        let mut body = line("committing");
        // Pendant tout le transfert, un remettant vivant la tient : pas un doute.
        (body.doubtful, body.in_flight) = (false, true);
        for line in [line("sending"), body] {
            let mut it = queued();
            let (said, cancels) = now(&mut it, line);
            assert_eq!(said, "Message en cours d'envoi…");
            assert!(!cancels);
        }
    }

    #[test]
    fn gone_is_said_when_the_service_says_so_then_fades() {
        let mut it = queued();
        now(&mut it, line("queued"));
        let (said, cancels) = now(&mut it, line("sent"));
        assert_eq!(said, "Message parti.");
        assert!(!cancels);
        it.shell.said_at = Instant::now().checked_sub(Duration::from_secs(60));
        assert_eq!(bottom(&mut it).0, "");
    }

    #[test]
    fn a_failure_or_a_doubt_leads_to_the_outbox() {
        for (state, expected) in [("failed", "non envoyé"), ("committing", "On ne sait pas")] {
            let mut it = queued();
            let (said, cancels) = now(&mut it, line(state));
            assert!(said.contains(expected) && !cancels, "{said}");
            assert_eq!(it.shell.offer, Some(Offer::Outbox));
            // Elle attend d'avoir été lue, et suit ce qu'on en décide.
            it.shell.said_at = Instant::now().checked_sub(Duration::from_secs(60));
            assert_eq!(bottom(&mut it).0, said);
            assert_eq!(now(&mut it, line("sent")).0, "Message parti.");
            assert_eq!(it.shell.offer, None);
        }
    }

    #[test]
    fn a_line_that_vanished_is_not_said_to_be_gone() {
        let mut it = queued();
        now(&mut it, line("queued"));
        it.say(Reply::Outbox(Vec::new()));
        assert_eq!(bottom(&mut it), (String::new(), false));
    }

    #[test]
    fn a_draft_kept_meanwhile_is_said_after_the_departure() {
        let kept = |it: &mut Played| {
            let window = it.shell.flight.open();
            it.shell.compose = Some(written("autre", None, window));
            it.shell.leave_compose();
            let id = Some(9);
            it.say(Reply::Saved { window, id });
        };
        let resume = Some(Offer::Draft { id: 9, under: None });
        // Rangé pendant l'attente : « Annuler l'envoi » reste d'abord.
        let mut it = queued();
        now(&mut it, line("queued"));
        kept(&mut it);
        let (said, cancels) = bottom(&mut it);
        assert!(said.contains("Il partira") && cancels, "{said}");
        assert_eq!(
            now(&mut it, line("sent")).0,
            "Message parti. Brouillon gardé."
        );
        assert_eq!(it.shell.offer, resume);
        // Rangé après le départ : tout de suite.
        let mut it = queued();
        now(&mut it, line("sent"));
        kept(&mut it);
        assert_eq!(bottom(&mut it).0, "Brouillon gardé.");
        assert_eq!(it.shell.offer, resume);
        // Supprimé avant le départ : il n'est pas gardé.
        let mut it = queued();
        kept(&mut it);
        it.shell.delete_draft(9, false);
        assert_eq!(now(&mut it, line("sent")).0, "Message parti.");
        assert_eq!(it.shell.offer, None);
    }

    #[test]
    fn another_sentence_is_never_overwritten() {
        let mut it = queued();
        it.shell.say(Tone::Failed, "Autre chose.");
        assert_eq!(now(&mut it, line("sent")).0, "Autre chose.");
        // Celle du brouillon resté garde le bouton, tant qu'il a un sens.
        let mut it = queued();
        it.say(Reply::DraftKept {
            id: 9,
            message: "refusé".to_owned(),
            transport: false,
        });
        let before = now(&mut it, line("queued"));
        assert!(before.0.contains("refusé") && before.1, "{before:?}");
        assert_eq!(now(&mut it, line("sending")), (before.0.clone(), false));
        assert_eq!(now(&mut it, line("sent")).0, before.0);
    }

    #[test]
    fn a_cancel_on_its_way_keeps_its_button_away() {
        let mut it = queued();
        it.shell.cancellable = None;
        it.shell.flight.cancel();
        it.shell.worker.ask(Request::Cancel { id: 3 });
        assert!(!now(&mut it, line("queued")).1);
    }
}
