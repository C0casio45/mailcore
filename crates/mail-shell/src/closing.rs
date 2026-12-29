//! Fermer pendant que quelque chose s'écrit : rien ne se perd sans un mot.
//!
//! La fenêtre reste ouverte, dit ce qui se finit, et se ferme seule quand tout est écrit. Elle ne
//! bloque rien : les écritures ont leur fil (`crate::fetching`, `crate::worker`), et ceci ne fait que
//! compter — les pièces qu'on enregistre, le message en cours d'écriture, un envoi pas encore en file.
//!
//! **Le message ouvert se range comme si on avait fermé sa fenêtre.** Ce qui est encore dans le canal
//! du service à la fin du processus n'a jamais eu lieu : c'est pourquoi on attend les réponses.
//!
//! Appelé depuis `App::logic` **et** depuis la fin de `App::ui`. `logic` seul tourne quand la
//! fenêtre est réduite ; `ui` seul voit le clic « Enregistrer » de l'image où l'on ferme.

use std::time::Duration;

use super::{Bench, Shell};
use crate::spoken::Spoken as _;
use crate::worker::Compose;

/// Une fermeture demandée, qui attend.
#[derive(Default)]
pub(super) struct Closing {
    waiting: bool,
    /// Ce qui n'a pas pu être enregistré depuis la demande.
    lost: Vec<String>,
    /// Ce qui est arrivé au message : pas rangé, ou pas parti.
    failures: Vec<String>,
    /// Le message a été refusé une fois : le redemander à chaque image serait une boucle.
    refused: bool,
    /// Le message tel qu'il a été confié au service, puis tel que le service l'a rangé.
    asked: Option<Compose>,
    kept: Option<Compose>,
    /// Tout est fini, ou l'utilisateur a choisi de partir quand même.
    decided: bool,
}

impl Closing {
    /// Le message de cette fenêtre est rangé.
    pub(super) fn stored(&mut self, window: u64) {
        if let Some(asked) = self.asked.take_if(|it| it.window == window) {
            self.kept = Some(asked);
        }
    }

    /// Il ne l'est pas.
    pub(super) fn not_stored(&mut self, draft: &Compose, why: &str) {
        self.asked.take_if(|it| it.window == draft.window);
        self.refused = self.waiting;
        let name = named(draft);
        self.failed(format!("Le message {name} n'a pas pu être rangé — {why}"));
    }

    /// L'envoi en vol n'a pas abouti. Il croyait l'avoir envoyé : on ne part pas sans le dire.
    pub(super) fn not_sent(&mut self, why: &str) {
        self.failed(format!("Le message n'est pas parti — {why}"));
    }

    /// L'envoi n'a pas de réponse lisible. `cause` dit pourquoi.
    pub(super) fn maybe_sent(&mut self, cause: &str) {
        self.failed(format!(
            "{cause} pendant l'envoi : le message est peut-être en file."
        ));
    }

    /// Un échec survenu depuis la demande : on ne part plus tout seul.
    pub(super) fn failed(&mut self, what: String) {
        if self.waiting {
            self.failures.push(what);
        }
    }
}

/// De quoi reconnaître un message.
fn named(draft: &Compose) -> String {
    match draft.subject.trim() {
        "" => "sans objet".to_owned(),
        subject => format!("« {} »", super::elide(subject, 60)),
    }
}

/// Ce que le service a peut-être déjà fait : fermer n'en décide plus, et la phrase ne doit pas dire que
/// c'est abandonné.
const UNSURE: [&str; 2] = ["l'envoi d'un message", "l'annulation d'un envoi"];

/// Combien de noms se lisent dans la question ; les suivants se comptent.
const NAMES: usize = 6;

impl Shell {
    /// Retient la fermeture tant qu'un enregistrement n'est pas fini, et ferme ensuite.
    ///
    /// Un message qui attend dans la file de **cette** application la retient aussi : fermée, il
    /// attendrait le prochain lancement, et rien ne le disait.
    pub(super) fn guard_closing(&mut self, ctx: &egui::Context) {
        // Ni un banc ni une capture n'enregistrent, et personne n'y répondrait.
        if self.closing.decided || self.bench != Bench::None || self.capturing {
            return;
        }
        let requested = ctx.input(|input| input.viewport().close_requested());
        if !requested && !self.closing.waiting {
            return;
        }
        // Une réponse déjà arrivée compte : fenêtre réduite, `ui` ne la lirait jamais.
        self.absorb();
        self.absorb_reading(ctx);
        if !self.closing.waiting {
            if self.parts.saving() == 0
                && self.unsaved.is_empty()
                && self.unfinished().is_empty()
                && self.typed().is_empty()
                && self.waiting_here() == 0
            {
                return;
            }
            self.closing.waiting = true;
            // Une dernière chance pour ce que le service n'avait pas pu prendre.
            self.save_the_unsaved();
            // Ce qui a échoué avant s'est déjà dit.
            self.parts.take_lost();
            // On ferme aussi depuis la barre des tâches : la question doit se voir.
            if ctx.input(|input| input.viewport().minimized == Some(true)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
        }
        self.save_the_open_message();
        self.closing.lost.extend(self.parts.take_lost());
        let silent = self.closing.lost.is_empty() && self.closing.failures.is_empty();
        let settled =
            self.unfinished().is_empty() && self.typed().is_empty() && self.waiting_here() == 0;
        if self.parts.saving() == 0 && silent && settled {
            self.leave(ctx);
            return;
        }
        if requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        // Le fil des pièces réveille déjà la fenêtre ; ceci couvre un réveil perdu.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    /// Le message ouvert, s'il porte quelque chose que le service n'a pas.
    fn unwritten(&self) -> Option<&Compose> {
        let known = |it: &Compose| {
            let kept = self.closing.kept.as_ref();
            kept.is_some_and(|kept| kept.says_the_same(it))
        };
        self.compose
            .as_ref()
            .filter(|it| !self.closing.refused && !it.is_untouched() && !known(it))
            .filter(|it| !self.is_as_opened(it))
    }

    /// Range le message ouvert, une demande à la fois. Un envoi ou une pièce en route passent
    /// d'abord : ils changent ce qu'il y a à ranger.
    fn save_the_open_message(&mut self) {
        if self.flight.is_sending() || self.closing.asked.is_some() {
            return;
        }
        let Some(open) = self.unwritten().cloned() else {
            return;
        };
        if self.flight.awaited(open.window) == 0 {
            self.closing.asked = Some(open.clone());
            self.save_draft(open);
        }
    }

    /// Ce que le service n'a pas encore confirmé, hors des pièces qu'on enregistre. [`UNSURE`] : partir
    /// ne l'arrête peut-être plus.
    fn unfinished(&self) -> Vec<&'static str> {
        let messages =
            self.flight.saving() > 0 || self.unwritten().is_some() || self.writing.is_waiting();
        [
            (self.flight.is_sending(), UNSURE[0]),
            (self.flight.is_cancelling(), UNSURE[1]),
            (messages, "le message en cours d'écriture"),
            // Laissé là, le brouillon d'un message en file le ferait envoyer deux fois.
            (self.flight.is_deleting(), "la suppression d'un brouillon"),
            (
                self.editor.as_ref().is_some_and(|it| it.saving),
                "la signature",
            ),
        ]
        .into_iter()
        .filter_map(|(waits, name)| waits.then_some(name))
        .collect()
    }

    /// Ce qui est à moitié saisi dans une page, et que personne d'autre ne garde. Ces pages avaient
    /// leur fenêtre, dont la croix posait la question ; la croix est maintenant celle-ci.
    fn typed(&self) -> Vec<&'static str> {
        let signature = self.editor.as_ref();
        let signature = signature.is_some_and(|it| !it.saving && it.unsaved());
        let filter = self.filters.as_ref().is_some_and(|it| it.unsaved());
        let account = self.settings.as_ref().is_some_and(|it| it.unsaved());
        [
            (signature, "une signature"),
            (filter, "un filtre"),
            (account, "un compte"),
        ]
        .into_iter()
        .filter_map(|(typed, name)| typed.then_some(name))
        .collect()
    }

    fn leave(&mut self, ctx: &egui::Context) {
        self.closing.decided = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    /// Vrai si la question est à l'écran : le clavier est à elle.
    pub(super) fn is_closing(&self) -> bool {
        self.closing.waiting
    }

    /// La question posée, pour les écrans d'essai.
    #[cfg(test)]
    pub(super) fn pretend_closing(&mut self) {
        self.closing.waiting = true;
    }

    /// La question, au-dessus de tout.
    pub(super) fn closing_window(&mut self, ctx: &egui::Context) {
        if !self.closing.waiting || self.closing.decided {
            return;
        }
        let pending = self.parts.saving_names();
        let unfinished = self.unfinished();
        let typed = self.typed();
        let queued = self.waiting_here();
        let frame = egui::Frame::popup(&ctx.global_style())
            .corner_radius(0)
            .inner_margin(16);
        let shown = egui::Modal::new(egui::Id::new("fermeture"))
            .backdrop_color(egui::Color32::from_black_alpha(60))
            .frame(frame)
            .show(ctx, |ui| {
                closing_body(ui, &pending, &unfinished, &typed, queued, &self.closing)
            });
        let (stay, leave) = shown.inner;
        if leave {
            self.leave(ctx);
        } else if stay || shown.should_close() {
            self.closing = Closing::default();
        }
    }
}

/// Rend « Ne pas fermer » et « Fermer ». `queued` : combien de messages attendent d'être remis d'ici.
fn closing_body(
    ui: &mut egui::Ui,
    pending: &[String],
    unfinished: &[&str],
    typed: &[&str],
    queued: usize,
    closing: &Closing,
) -> (bool, bool) {
    let lost = &closing.lost;
    let waits = !pending.is_empty() || !unfinished.is_empty();
    ui.set_width((ui.ctx().content_rect().width() - 80.0).clamp(240.0, 440.0));
    if waits {
        let title = if pending.is_empty() {
            "Enregistrement…".to_owned()
        } else {
            waiting_title(pending.len())
        };
        ui.label(egui::RichText::new(title).strong().size(17.0));
        ui.add_space(4.0);
        if closing.failures.is_empty() && lost.is_empty() {
            ui.label("La fenêtre se fermera dès que ce sera fini.");
            ui.add_space(8.0);
        }
        let (unsure, dropped): (Vec<&str>, Vec<&str>) =
            unfinished.iter().partition(|it| UNSURE.contains(it));
        if !unsure.is_empty() {
            ui.weak("Peut-être déjà fait, même si vous fermez :");
            for name in unsure {
                ui.label(format!("• {name}"));
            }
        }
        if !pending.is_empty() || !dropped.is_empty() {
            ui.weak("Fermer quand même abandonne :");
        }
        for name in dropped {
            ui.label(format!("• {name}"));
        }
        names(ui, pending);
        ui.add_space(8.0);
    }
    if queued > 0 {
        ui.label(egui::RichText::new(not_gone(queued)).strong().size(17.0));
        ui.add_space(4.0);
        ui.label(if queued == 1 {
            "Si vous fermez maintenant, il attendra le prochain lancement de mailcore."
        } else {
            "Si vous fermez maintenant, ils attendront le prochain lancement de mailcore."
        });
        ui.add_space(8.0);
    }
    if !typed.is_empty() {
        ui.colored_label(
            crate::theme::warn(ui.ctx()),
            "Ce que vous avez saisi n'est pas enregistré :",
        );
        for name in typed {
            ui.label(format!("• {name}"));
        }
        ui.add_space(8.0);
    }
    for failure in &closing.failures {
        let text = egui::RichText::new(failure).color(crate::theme::warn(ui.ctx()));
        ui.add(egui::Label::new(text).wrap());
        ui.add_space(8.0);
    }
    if !lost.is_empty() {
        ui.colored_label(crate::theme::warn(ui.ctx()), lost_title(lost.len()));
        names(ui, lost);
        ui.add_space(8.0);
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        // Pas « Annuler » : à côté de « l'envoi d'un message », il se lisait « annuler l'envoi ».
        let stay = crate::theme::by_default(ui, "Ne pas fermer")
            .first()
            .clicked();
        // La question peut changer sous le pointeur : elle se relit.
        let label = if waits || queued > 0 || !typed.is_empty() || !closing.failures.is_empty() {
            "Fermer quand même"
        } else {
            "Fermer"
        };
        (stay, crate::settle::button(ui, ("fermer", label), label))
    })
    .inner
}

fn not_gone(count: usize) -> String {
    match count {
        1 => "Un message n'est pas encore parti".to_owned(),
        many => format!("{many} messages ne sont pas encore partis"),
    }
}

fn waiting_title(count: usize) -> String {
    match count {
        1 => "Enregistrement d'une pièce…".to_owned(),
        many => format!("Enregistrement de {many} pièces…"),
    }
}

fn lost_title(count: usize) -> String {
    match count {
        1 => "Une pièce n'a pas été enregistrée :".to_owned(),
        many => format!("{many} pièces n'ont pas été enregistrées :"),
    }
}

fn names(ui: &mut egui::Ui, names: &[String]) {
    for name in names.iter().take(NAMES) {
        ui.add(egui::Label::new(format!("• {name}")).wrap());
    }
    if let Some(more) = names.len().checked_sub(NAMES).filter(|it| *it > 0) {
        ui.label(format!("et {more} de plus"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::answers::{Played, written};
    use super::*;
    use crate::fetching::{Outcome, Reason};
    use crate::parts::Ask;
    use crate::settle::tests::{click, place, texts_of};
    use crate::worker::{Reply, Request};
    use mailapi::dto;

    struct Window {
        shell: Shell,
        ctx: egui::Context,
        time: f64,
    }

    /// Ce qu'une image a produit.
    struct Drawn {
        cancelled: bool,
        closed: bool,
        texts: Vec<(String, egui::Pos2)>,
    }

    impl Drawn {
        fn says(&self, text: &str) -> bool {
            self.texts.iter().any(|it| it.0.contains(text))
        }
    }

    impl Window {
        fn new(shell: Shell) -> Self {
            Self {
                shell,
                ctx: egui::Context::default(),
                time: 10.0,
            }
        }

        /// Deux pièces en route ; leur message n'est plus à l'écran.
        fn saving() -> Self {
            let mut shell = super::super::tests::reading();
            shell.parts.pretend_saving(7, &["devis.pdf", "photo.jpg"]);
            Self::new(shell)
        }

        fn frame(&mut self, close: bool, events: Vec<egui::Event>) -> Drawn {
            self.time += 0.3;
            let mut input = egui::RawInput {
                time: Some(self.time),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            };
            if close {
                let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
                root.events.push(egui::ViewportEvent::Close);
            }
            let shell = &mut self.shell;
            let output = self.ctx.run_ui(input, |ui| {
                shell.guard_closing(ui.ctx());
                shell.absorb();
                shell.closing_window(ui.ctx());
                shell.guard_closing(ui.ctx());
            });
            let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
            let drawn = Drawn {
                cancelled: commands.contains(&egui::ViewportCommand::CancelClose),
                closed: commands.contains(&egui::ViewportCommand::Close),
                texts: texts_of(&output),
            };
            output.drop_without_applying_deltas();
            drawn
        }

        fn close(&mut self) -> Drawn {
            self.frame(true, Vec::new())
        }

        fn wait(&mut self) -> Drawn {
            self.frame(false, Vec::new())
        }

        /// Cherche le bouton à l'écran, comme l'utilisateur.
        fn press(&mut self, label: &str) -> Drawn {
            for _ in 0..3 {
                self.wait();
            }
            let at = place(&self.wait().texts, label);
            self.frame(false, click(at))
        }
    }

    fn failed() -> Outcome {
        Outcome::Failed {
            reason: Reason::Refused,
            saving: true,
            message: "disque plein".to_owned(),
        }
    }

    fn done() -> Outcome {
        Outcome::Saved(crate::pieces::Saved {
            path: "x".into(),
            marked: true,
        })
    }

    #[test]
    fn closing_waits_for_the_saves_and_then_happens_alone() {
        let mut window = Window::saving();
        assert!(window.close().cancelled, "fermée quand même");
        let drawn = window.wait();
        assert!(!drawn.closed);
        for text in ["Enregistrement de 2 pièces…", "devis.pdf", "photo.jpg"] {
            assert!(drawn.says(text), "{text} : {:?}", drawn.texts);
        }
        // Une seconde croix n'y change rien.
        assert!(window.close().cancelled);

        window.shell.parts.arrived(7, 0, done());
        assert!(!window.wait().closed);
        window.shell.parts.arrived(7, 1, done());
        assert!(window.wait().closed, "reste ouverte");
        // La fermeture qu'elle a demandée passe.
        assert!(!window.close().cancelled);
    }

    /// Réduite et fermée depuis la barre des tâches : eframe n'appelle alors que `logic`, sans rien
    /// dessiner.
    #[test]
    fn a_minimised_window_waits_too_and_comes_back_to_ask() {
        let mut window = Window::saving();
        window.wait();
        let close = |window: &mut Window| {
            let mut input = egui::RawInput::default();
            let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            root.events.push(egui::ViewportEvent::Close);
            root.minimized = Some(true);
            let shell = &mut window.shell;
            let output = window.ctx.run_logic(&input, |ctx| shell.guard_closing(ctx));
            output
                .viewport_commands
                .get(&egui::ViewportId::ROOT)
                .cloned()
                .unwrap_or_default()
        };
        let commands = close(&mut window);
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(commands.contains(&egui::ViewportCommand::Minimized(false)));
        // La première image mesure la question, la suivante la montre.
        window.wait();
        assert!(window.wait().says("devis.pdf"));
        // Le contrôle : sans rien en route, elle se ferme.
        let mut idle = Window::new(super::super::tests::reading());
        idle.wait();
        assert!(close(&mut idle).is_empty());
    }

    #[test]
    fn closing_with_nothing_to_save_is_immediate() {
        let drawn = Window::new(super::super::tests::reading()).close();
        assert!(!drawn.cancelled && !drawn.says("Enregistrement"));
    }

    /// Une fenêtre dont le test joue le service, avec un message en cours d'écriture.
    fn writing(text: &str) -> (Window, Played) {
        let mut it = Played::new();
        it.shell.compose = Some(written(text, None, 1));
        let shell = std::mem::replace(&mut it.shell, super::super::tests::reading());
        (Window::new(shell), it)
    }

    /// Le défaut : fermer l'application perdait le message en cours d'écriture, sans un mot.
    #[test]
    fn the_message_being_written_is_saved_before_the_window_goes() {
        let (mut window, service) = writing("trois paragraphes");
        assert!(window.close().cancelled, "fermée, et le message avec");
        assert_eq!(service.saved(), ["trois paragraphes"]);
        assert!(!window.wait().closed, "partie avant la réponse");
        assert!(service.saved().is_empty(), "demandé deux fois");
        let saved = |id| Reply::Saved {
            window: 1,
            id: Some(id),
        };
        // Une ligne de plus, tapée pendant que l'enregistrement voyageait : elle compte aussi.
        window
            .shell
            .compose
            .as_mut()
            .unwrap()
            .text
            .push_str(", quatre");
        service.says.send(saved(9)).unwrap();
        assert!(!window.wait().closed);
        window.wait();
        assert_eq!(service.saved(), ["trois paragraphes, quatre"]);
        service.says.send(saved(9)).unwrap();
        window.wait();
        assert!(window.wait().closed || !window.close().cancelled);
    }

    /// Réduite, `ui` ne tourne pas : la réponse du service doit se lire quand même.
    #[test]
    fn a_minimised_window_saves_the_message_and_leaves() {
        let (mut window, service) = writing("trois paragraphes");
        window.wait();
        let logic = |window: &mut Window, close: bool| {
            let mut input = egui::RawInput::default();
            let root = input.viewports.entry(egui::ViewportId::ROOT).or_default();
            root.minimized = Some(true);
            if close {
                root.events.push(egui::ViewportEvent::Close);
            }
            let shell = &mut window.shell;
            window
                .ctx
                .run_logic(&input, |ctx| shell.guard_closing(ctx))
                .viewport_commands
                .get(&egui::ViewportId::ROOT)
                .cloned()
                .unwrap_or_default()
        };
        let commands = logic(&mut window, true);
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert_eq!(service.saved(), ["trois paragraphes"]);
        let id = Some(9);
        service.says.send(Reply::Saved { window: 1, id }).unwrap();
        let commands = logic(&mut window, false);
        assert!(commands.contains(&egui::ViewportCommand::Close));
    }

    #[test]
    fn a_message_that_cannot_be_saved_keeps_the_window_and_says_so() {
        let (mut window, service) = writing("trois paragraphes");
        window.close();
        let mut asked = service.take();
        let Some(Request::SaveDraft(draft)) = asked.pop() else {
            panic!("{asked:?}");
        };
        let failed = Reply::SaveFailed {
            draft,
            message: "le service n'a pas répondu".to_owned(),
            transport: true,
        };
        service.says.send(failed).unwrap();
        window.wait();
        window.wait();
        let drawn = window.wait();
        assert!(!drawn.closed);
        assert!(drawn.says("n'a pas pu être rangé"), "{:?}", drawn.texts);
        assert!(service.saved().is_empty(), "redemandé en boucle");
        // On reste : le message est toujours là, une seule fois.
        assert!(!window.press("Ne pas fermer").closed);
        assert!(!window.shell.is_closing());
        assert_eq!(
            window.shell.compose.as_ref().unwrap().text,
            "trois paragraphes"
        );
        assert!(
            window.shell.unsaved.is_empty(),
            "le même message, deux fois"
        );
        // On part quand même.
        window.close();
        assert!(window.press("Fermer quand même").closed);
    }

    /// « Brouillon gardé ici : ne fermez pas mailcore », et rien ne retenait la fermeture.
    #[test]
    fn a_draft_kept_here_holds_the_window() {
        let (mut window, service) = writing("");
        window.shell.compose = None;
        window.shell.unsaved.push(written("gardé ici", None, 4));
        assert!(window.close().cancelled);
        assert_eq!(service.saved(), ["gardé ici"]);
        let id = Some(9);
        service.says.send(Reply::Saved { window: 4, id }).unwrap();
        window.wait();
        assert!(window.wait().closed || !window.close().cancelled);
    }

    /// Un envoi encore dans le canal mourait avec le processus.
    #[test]
    fn a_send_still_on_its_way_holds_the_window_and_a_refusal_keeps_it() {
        for accepted in [true, false] {
            let (mut window, service) = writing("à envoyer");
            window.shell.flight.send(1, None);
            assert!(window.close().cancelled, "l'envoi meurt avec la fenêtre");
            assert!(service.saved().is_empty(), "rangé pendant son envoi");
            let reply = if accepted {
                Reply::Queued(Box::new(dto::Queued {
                    id: 3,
                    size: 1,
                    recipients: Vec::new(),
                    hold: 0,
                }))
            } else {
                Reply::Failed {
                    what: "envoi",
                    message: "adresse invalide".to_owned(),
                    transport: false,
                }
            };
            service.says.send(reply).unwrap();
            window.wait();
            if accepted {
                // Mis en file n'est pas parti : elle attend que cette application l'ait remis.
                assert!(!window.wait().closed, "fermée avant la remise");
                let gone = Reply::Outbox(vec![in_queue("sent")]);
                service.says.send(gone).unwrap();
                assert!(window.wait().closed || !window.close().cancelled);
            } else {
                // Il croyait l'avoir envoyé : partir sans un mot serait lui mentir.
                window.wait();
                let drawn = window.wait();
                assert!(
                    !drawn.closed && drawn.says("n'est pas parti"),
                    "{:?}",
                    drawn.texts
                );
            }
        }
    }

    /// La signature avait sa fenêtre, dont la croix posait la question. La croix est maintenant celle
    /// de l'application.
    #[test]
    fn what_is_half_typed_in_a_page_holds_the_window() {
        let mut window = Window::new(super::super::tests::reading());
        let mut editor = crate::signature::Editor::new(1, None);
        window.shell.editor = Some(crate::signature::Editor::new(1, None));
        assert!(!window.close().cancelled, "le contrôle : rien n'est tapé");
        window = Window::new(super::super::tests::reading());
        editor.type_in_the_middle('é');
        window.shell.editor = Some(editor);
        assert!(window.close().cancelled);
        window.wait();
        let drawn = window.wait();
        assert!(
            !drawn.closed && drawn.says("une signature"),
            "{:?}",
            drawn.texts
        );
        assert!(!window.press("Ne pas fermer").closed);
        assert!(window.shell.editor.is_some());
        window.close();
        assert!(window.press("Fermer quand même").closed);
    }

    #[test]
    fn a_half_typed_account_holds_the_window_too() {
        let page = |name: &str| {
            let mut form = crate::settings::AccountForm::new();
            form.host = name.to_owned();
            crate::settings::Page {
                declaring: Some(form),
                ..crate::settings::Page::default()
            }
        };
        let mut window = Window::new(super::super::tests::reading());
        window.shell.settings = Some(page(""));
        assert!(!window.close().cancelled, "le contrôle : rien n'est tapé");
        let mut window = Window::new(super::super::tests::reading());
        window.shell.settings = Some(page("atelier"));
        assert!(window.close().cancelled);
        window.wait();
        assert!(window.wait().says("un compte"));
    }

    #[test]
    fn a_half_typed_filter_holds_the_window_too() {
        for (name, held) in [("", false), ("Factures", true)] {
            let mut window = Window::new(super::super::tests::reading());
            window.shell.open_filters();
            let mut form = crate::filters::Form::new(1);
            form.name = name.to_owned();
            window.shell.filters.as_mut().unwrap().editing = Some(form);
            assert_eq!(window.close().cancelled, held, "« {name} »");
            if held {
                window.wait();
                assert!(window.wait().says("un filtre"));
            }
        }
    }

    /// Fermée entre la mise en file et la suppression du brouillon : la demande mourait dans le
    /// canal, et le message parti attendait dans les brouillons d'être envoyé de nouveau.
    #[test]
    fn the_draft_of_a_sent_message_is_deleted_before_the_window_goes() {
        for deleted in [true, false] {
            let (mut window, service) = writing("à envoyer");
            window.shell.compose = Some(written("à envoyer", Some(9), 1));
            window.shell.flight.send(1, Some(9));
            assert!(window.close().cancelled);
            let queued = Reply::Queued(Box::new(dto::Queued {
                id: 3,
                size: 1,
                recipients: Vec::new(),
                hold: 0,
            }));
            service.says.send(queued).unwrap();
            for _ in 0..3 {
                assert!(!window.wait().closed, "le brouillon est encore là");
            }
            assert!(window.wait().says("la suppression d'un brouillon"));
            let reply = if deleted {
                Reply::DraftDeleted { id: 9 }
            } else {
                Reply::DraftKept {
                    id: 9,
                    message: "disque plein".to_owned(),
                    transport: false,
                }
            };
            service.says.send(reply).unwrap();
            let gone = Reply::Outbox(vec![in_queue("sent")]);
            service.says.send(gone).unwrap();
            if deleted {
                assert!(window.wait().closed || window.wait().closed);
            } else {
                window.wait();
                window.wait();
                let drawn = window.wait();
                assert!(!drawn.closed && drawn.says("Ne le renvoyez pas"));
            }
        }
    }

    /// Le contrôle : une fenêtre d'écriture vide ne retient personne.
    #[test]
    fn an_empty_message_does_not_hold_the_window() {
        let (mut window, service) = writing("");
        window.shell.compose.as_mut().unwrap().to.clear();
        assert!(!window.close().cancelled);
        assert!(service.take().is_empty());
    }

    #[test]
    fn a_save_that_fails_while_closing_keeps_the_window() {
        let mut window = Window::saving();
        window.close();
        window.shell.parts.arrived(7, 0, failed());
        window.shell.parts.arrived(7, 1, done());
        window.wait();
        let drawn = window.wait();
        assert!(!drawn.closed, "l'échec se perd avec la fenêtre");
        assert!(drawn.says("devis.pdf — disque plein"), "{:?}", drawn.texts);
        assert!(!drawn.says("photo.jpg"));
        assert!(window.press("Fermer").closed);
    }

    /// La fenêtre se ferme pendant qu'une pièce se dépose, et le dépôt échoue : le message est rangé sans
    /// elle, et il faut le savoir avant de partir.
    #[test]
    fn a_piece_that_could_not_be_joined_keeps_the_window() {
        for fails in [true, false] {
            let (mut window, service) = writing("avec le devis");
            window.shell.flight.attach(1);
            assert!(window.close().cancelled);
            let reply = if fails {
                Reply::AttachFailed {
                    window: 1,
                    message: "devis.pdf : illisible".to_owned(),
                    transport: false,
                }
            } else {
                Reply::Attached {
                    window: 1,
                    attached: Box::new(dto::Attached {
                        filename: "devis.pdf".to_owned(),
                        blob: "00".repeat(32),
                        size: 3,
                    }),
                }
            };
            service.says.send(reply).unwrap();
            window.wait();
            assert_eq!(service.saved(), ["avec le devis"]);
            let id = Some(3);
            service.says.send(Reply::Saved { window: 1, id }).unwrap();
            let drawn = window.wait();
            assert_eq!(drawn.closed, !fails);
            if fails {
                window.wait();
                let drawn = window.wait();
                assert!(
                    !drawn.closed && drawn.says("devis.pdf"),
                    "{:?}",
                    drawn.texts
                );
            }
        }
    }

    /// Le message est peut-être déjà en file : rien ne dit que fermer l'abandonne.
    #[test]
    fn closing_does_not_promise_to_give_up_a_send() {
        for (sending, saving) in [(true, false), (true, true), (false, true)] {
            let mut window = Window::new(super::super::tests::reading());
            if sending {
                window.shell.flight.send(1, None);
            }
            if saving {
                window.shell.flight.save(2);
            }
            window.close();
            window.wait();
            let drawn = window.wait();
            assert_eq!(drawn.says("abandonne"), saving, "{:?}", drawn.texts);
            assert_eq!(drawn.says("Peut-être déjà fait"), sending);
            assert_eq!(drawn.says("l'envoi d'un message"), sending);
        }
    }

    #[test]
    fn the_two_answers_are_obeyed() {
        let mut window = Window::saving();
        window.close();
        assert!(!window.press("Ne pas fermer").closed);
        assert!(!window.shell.is_closing() && window.shell.parts.saving() == 2);
        // Restée ouverte, elle ne se ferme pas toute seule après coup.
        window.shell.parts.arrived(7, 0, done());
        window.shell.parts.arrived(7, 1, done());
        assert!(!window.wait().closed);

        let mut window = Window::saving();
        window.close();
        assert!(window.press("Fermer quand même").closed);
        assert!(!window.close().cancelled);
    }

    fn in_queue(state: &str) -> dto::Outgoing {
        serde_json::from_value(serde_json::json!({
            "id": 3, "account": 1, "sender": "a@exemple.invalid",
            "recipients": ["b@exemple.invalid"], "state": state,
            "doubtful": state == "committing", "attempts": 0, "queued_at": 1,
            "last_error": null, "resendable": false,
        }))
        .unwrap()
    }

    /// Fermé dans les dix secondes qui suivent « Envoyer », le message attendait le prochain lancement
    /// sans que rien ne le dise.
    #[test]
    fn a_message_still_in_the_queue_here_holds_the_window_until_it_leaves() {
        let (mut window, service) = writing("");
        window.shell.compose = None;
        window.shell.outbox = vec![in_queue("queued")];
        assert!(window.close().cancelled, "fermée sans rien dire");
        window.wait();
        let drawn = window.wait();
        assert!(!drawn.closed);
        assert!(
            drawn.says("Un message n'est pas encore parti"),
            "{:?}",
            drawn.texts
        );
        assert!(
            drawn.says("il attendra le prochain lancement"),
            "{:?}",
            drawn.texts
        );
        assert!(
            !drawn.says("abandonne"),
            "rien n'est perdu : {:?}",
            drawn.texts
        );
        // Il part : elle se ferme seule.
        let gone = Reply::Outbox(vec![in_queue("sent")]);
        service.says.send(gone).unwrap();
        assert!(window.wait().closed);

        // Et l'on peut ne pas attendre.
        let mut window = Window::new(super::super::tests::reading());
        window.shell.outbox = vec![in_queue("queued"), in_queue("queued")];
        window.close();
        window.wait();
        assert!(window.wait().says("2 messages ne sont pas encore partis"));
        assert!(window.press("Fermer quand même").closed);
    }

    /// À peine envoyé, la file relue ne l'a pas encore : l'annonce du bas suffit.
    #[test]
    fn a_message_just_sent_holds_the_window_before_the_queue_is_read_again() {
        let mut window = Window::new(super::super::tests::reading());
        window
            .shell
            .is_leaving(3, 10, "Message en file.".to_owned());
        assert!(window.close().cancelled);
    }

    /// Rien n'attend, ou ce n'est pas cet ordinateur qui remet : aucune question.
    #[test]
    fn nothing_waiting_here_means_no_question() {
        for state in ["sent", "failed", "committing", "sending"] {
            let mut window = Window::new(super::super::tests::reading());
            window.shell.outbox = vec![in_queue(state)];
            assert!(!window.close().cancelled, "{state}");
        }
        // Son compte est à réparer : attendre ici ne le ferait pas partir.
        let mut held = in_queue("queued");
        held.last_error = Some("Le mot de passe de ce compte manque.".to_owned());
        let mut window = Window::new(super::super::tests::reading());
        window.shell.outbox = vec![held];
        assert!(!window.close().cancelled, "le compte est à réparer");
        let mut window = Window::new(super::super::tests::reading());
        window.shell.worker = crate::worker::Worker::far();
        window.shell.outbox = vec![in_queue("queued")];
        window
            .shell
            .is_leaving(4, 10, "Message en file.".to_owned());
        assert!(!window.close().cancelled, "le service distant le remet");
    }

    /// Une pièce qui se lit pour être enregistrée compte aussi, puis la question qu'elle pose.
    #[test]
    fn a_piece_still_being_read_or_asked_about_holds_the_window() {
        let mut window = Window::new(super::super::tests::reading());
        window.shell.parts.pretend_opened(1, "releve.pdf");
        window.shell.parts.save(0);
        assert!(matches!(
            window.shell.parts.take_asks().as_slice(),
            [Ask::Fetch(_)]
        ));
        assert!(window.close().cancelled);
        // Ses octets sont ceux d'un programme : elle ne s'écrit pas sans réponse.
        let program = crate::parts::tests::a_program("releve.pdf");
        window.shell.parts.arrived(1, 0, program);
        window.wait();
        let drawn = window.wait();
        assert!(
            !drawn.closed && drawn.says("releve.pdf"),
            "{:?}",
            drawn.texts
        );
    }

    /// « Annuler l'envoi », puis fermer aussitôt : la réponse arrive pendant qu'on attend. Partir sans un
    /// mot laissait croire à une annulation qui n'avait pas eu lieu.
    #[test]
    fn a_cancel_that_did_not_work_holds_the_window_and_says_it() {
        let back = || -> dto::Draft {
            serde_json::from_value(serde_json::json!({
                "id": 8, "account": 1, "to": "b@exemple.invalid", "cc": "", "bcc": "",
                "subject": "", "body": "rendu", "in_reply_to": null, "references": [],
                "sign": true, "attachments": [], "updated_at": 1, "label": "",
            }))
            .unwrap()
        };
        let answered = |cancelled, draft: Option<dto::Draft>, missing: &[&str]| Reply::Cancelled {
            id: 3,
            cancelled,
            draft: draft.map(Box::new),
            missing: missing.iter().map(|it| (*it).to_owned()).collect(),
        };
        let failed = |transport| Reply::Failed {
            what: "annulation",
            message: "coupé".to_owned(),
            transport,
        };
        for (reply, words) in [
            (answered(false, None, &[]), Some("Trop tard")),
            (failed(true), Some("part peut-être quand même")),
            (failed(false), Some("n'a pas pu être annulé")),
            (
                Reply::Unsure { what: "annulation" },
                Some("part peut-être quand même"),
            ),
            (answered(true, None, &[]), Some("n'a pas pu être récupéré")),
            (
                answered(true, Some(back()), &["devis.pdf"]),
                Some("sans sa pièce devis.pdf"),
            ),
            (
                answered(true, Some(back()), &[dto::PARTLY_READ]),
                Some("pas pu être relu en entier"),
            ),
            (Reply::CancelGone { id: 3 }, Some("n'attend plus de partir")),
            // Le contrôle : annulé et rendu entier, il n'y a rien à dire.
            (answered(true, Some(back()), &[]), None),
        ] {
            let label = format!("{reply:?}");
            let mut it = Played::new();
            let shell = std::mem::replace(&mut it.shell, super::super::tests::reading());
            let mut window = Window::new(shell);
            window.shell.flight.cancel();
            assert!(window.close().cancelled, "{label}");
            it.says.send(reply).unwrap();
            let mut drawn = window.wait();
            let mut closed = drawn.closed;
            for _ in 0..4 {
                for request in it.take() {
                    if let Request::SaveDraft(draft) = request {
                        let window = draft.window;
                        let id = Some(8);
                        it.says.send(Reply::Saved { window, id }).unwrap();
                    }
                }
                drawn = window.wait();
                closed |= drawn.closed;
            }
            assert_eq!(closed, words.is_none(), "{label}");
            if let Some(words) = words {
                assert!(drawn.says(words), "{label} : {:?}", drawn.texts);
                assert!(window.press("Fermer quand même").closed, "{label}");
            }
        }
    }
}
