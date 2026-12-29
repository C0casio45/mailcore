//! La rédaction dans la fenêtre : ce qui s'y voit, et ce qui ne s'y perd pas.

#![allow(clippy::unwrap_used)]

use super::super::answers::{Played, written};
use super::super::moving;
use super::*;
use crate::settle::tests::{click, key, place, texts_of};
use crate::worker::Reply;

/// La fenêtre entière, un service joué derrière.
pub(in super::super) struct Desk {
    pub(in super::super) it: Played,
    pub(in super::super) ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
}

impl Desk {
    pub(in super::super) fn new() -> Self {
        Self {
            it: Played::new(),
            ctx: egui::Context::default(),
            size: egui::vec2(1_280.0, 800.0),
            time: 10.0,
        }
    }

    pub(in super::super) fn of(it: Played, width: f32) -> Self {
        Self {
            it,
            size: egui::vec2(width, 800.0),
            ..Self::new()
        }
    }

    /// Un clic, ces touches tenues.
    pub(in super::super) fn click_with(
        &mut self,
        label: &str,
        modifiers: egui::Modifiers,
    ) -> Vec<(String, egui::Pos2)> {
        let at = place(&self.play(Vec::new()), label);
        self.hold(modifiers, click(at))
    }

    pub(in super::super) fn press_with(
        &mut self,
        it: egui::Key,
        modifiers: egui::Modifiers,
    ) -> Vec<(String, egui::Pos2)> {
        let mut down = key(it, true);
        if let egui::Event::Key {
            modifiers: held, ..
        } = &mut down
        {
            *held = modifiers;
        }
        self.hold(modifiers, vec![down])
    }

    fn hold(
        &mut self,
        modifiers: egui::Modifiers,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Pos2)> {
        let mut all = vec![egui::Event::ModifiersChanged(modifiers)];
        all.extend(events);
        self.play(all);
        self.play(vec![egui::Event::ModifiersChanged(egui::Modifiers::NONE)])
    }

    /// Une image avec ces évènements, puis deux pour que tout se pose.
    pub(in super::super) fn play(&mut self, events: Vec<egui::Event>) -> Vec<(String, egui::Pos2)> {
        let mut texts = Vec::new();
        let mut events = Some(events);
        for _ in 0..3 {
            self.time += 0.3;
            let input = egui::RawInput {
                time: Some(self.time),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                events: events.take().unwrap_or_default(),
                ..egui::RawInput::default()
            };
            let shell = &mut self.it.shell;
            let output = self.ctx.run_ui(input, |ui| {
                shell.panes(ui);
                shell.keyboard(ui.ctx());
            });
            texts = texts_of(&output);
            output.drop_without_applying_deltas();
        }
        let clash = texts.iter().find(|it| it.0.contains(" use of "));
        assert!(clash.is_none(), "identifiant en double : {clash:?}");
        texts
    }

    pub(in super::super) fn play_still(&mut self) -> Vec<(String, egui::Pos2)> {
        self.play(Vec::new())
    }

    pub(in super::super) fn press(&mut self, it: egui::Key) -> Vec<(String, egui::Pos2)> {
        self.play(vec![key(it, true), key(it, false)])
    }

    pub(in super::super) fn click(&mut self, label: &str) -> Vec<(String, egui::Pos2)> {
        let at = place(&self.play(Vec::new()), label);
        self.play(click(at))
    }

    fn compose(&mut self) -> &mut Compose {
        self.it.shell.compose.as_mut().unwrap()
    }

    /// Ce qui a été confié au service pour être rangé.
    fn kept(&self) -> Vec<Compose> {
        self.it
            .take()
            .into_iter()
            .filter_map(|it| match it {
                Request::SaveDraft(draft) => Some(*draft),
                _ => None,
            })
            .collect()
    }

    fn status(&self) -> &str {
        self.it.shell.status.as_ref().map_or("", |it| &it.1)
    }
}

pub(in super::super) fn says(texts: &[(String, egui::Pos2)], label: &str) -> bool {
    texts.iter().any(|it| it.0 == label)
}

fn piece(name: &str) -> Box<dto::Attached> {
    Box::new(
        serde_json::from_value(serde_json::json!({
            "blob": "00", "filename": name, "mime": "application/pdf",
            "content_type": "application/pdf", "size": 3
        }))
        .unwrap(),
    )
}

/// « À » montre le nom ; l'adresse est au survol, et le texte entier revient au clic comme à Tab.
#[test]
fn a_recipient_reads_as_a_name_and_a_click_gives_the_address_back() {
    let mut desk = Desk::new();
    let entire = "Claire Fontaine <claire@exemple.fr>, marc@exemple.fr";
    let mut draft = written("bonjour", None, 5);
    draft.to = entire.to_owned();
    desk.it.shell.compose = Some(draft);
    let shown = "Claire Fontaine, marc@exemple.fr";
    let texts = desk.play_still();
    assert!(says(&texts, shown) && !says(&texts, entire), "{texts:?}");
    let texts = desk.click(shown);
    assert!(says(&texts, entire), "{texts:?}");
    assert_eq!(desk.it.shell.compose.as_ref().unwrap().to, entire);
    // Le contrôle : un nom qui trompe laisse voir la vraie adresse.
    for name in ["\"banque@exemple.fr\"", "Ban\u{202e}euq", "Ban\u{200b}que"] {
        let mut desk = Desk::new();
        let mut draft = written("bonjour", None, 5);
        draft.to = format!("{name} <voleur@ailleurs.fr>");
        desk.it.shell.compose = Some(draft);
        let texts = desk.play_still();
        assert!(
            texts.iter().any(|it| it.0.contains("voleur@ailleurs.fr")),
            "{texts:?}"
        );
    }
}

#[test]
fn an_answer_is_written_under_its_message_and_a_new_message_takes_the_pane() {
    let mut desk = Desk::new();
    let texts = desk.click("Répondre à a@exemple.fr…");
    assert!(desk.compose().under == Some(1));
    for label in [
        "corps",
        "Envoyer",
        "Joindre un fichier",
        "Jeter le brouillon",
    ] {
        assert!(says(&texts, label), "{label} : {texts:?}");
    }
    assert!(place(&texts, "corps").y < place(&texts, "Envoyer").y);
    assert!(!says(&texts, "Archiver"), "un geste pendant qu'on écrit");
    // L'objet est celui du message au-dessus ; il se montre au clic.
    let texts = desk.click("Objet");
    assert!(says(&texts, "Re: Le sujet"), "{texts:?}");

    let mut desk = Desk::new();
    let texts = desk.click("Écrire");
    assert!(
        says(&texts, "Envoyer") && says(&texts, "Objet"),
        "{texts:?}"
    );
    assert!(!says(&texts, "corps"), "le message est resté dessous");
    // Quittée, le message revient.
    let texts = desk.press(egui::Key::Escape);
    assert!(says(&texts, "corps") && says(&texts, "Archiver"));

    // Dans une petite fenêtre, il n'y a pas la place pour deux ; « Retour » rend le message.
    let mut desk = Desk::new();
    desk.size = egui::vec2(800.0, 500.0);
    desk.it.shell.reader_front = true;
    desk.play(Vec::new());
    let texts = desk.click("Répondre à a@exemple.fr…");
    assert!(
        says(&texts, "Envoyer") && !says(&texts, "corps"),
        "{texts:?}"
    );
    let texts = desk.click("‹ Retour");
    assert!(says(&texts, "corps"), "{texts:?}");
}

#[test]
fn the_others_are_one_click_away() {
    let mut desk = Desk::new();
    let texts = desk.click("Répondre à a@exemple.fr…");
    assert!(says(&texts, "Ajouter b@exemple.fr"), "{texts:?}");
    let texts = desk.click("Ajouter b@exemple.fr");
    assert_eq!(desk.compose().cc, "b@exemple.fr");
    assert!(says(&texts, "Copie cachée") && !says(&texts, "Ajouter b@exemple.fr"));
}

#[test]
fn escape_keeps_what_was_typed_says_it_once_stored_and_gives_it_back() {
    let mut desk = Desk::new();
    desk.click("Répondre à a@exemple.fr…");
    // Le curseur est dans le corps, au-dessus de la citation.
    desk.play(vec![egui::Event::Text("D'accord.".to_owned())]);
    assert!(
        desk.compose().text.starts_with("D'accord."),
        "{:?}",
        desk.compose().text
    );
    let text = desk.compose().text.clone();
    desk.it.take();
    desk.press(egui::Key::Escape);
    assert!(desk.it.shell.compose.is_none());
    let kept = desk.kept();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].text, text);
    assert_eq!(desk.status(), "", "dit avant que le service l'ait");
    let (window, id) = (kept[0].window, Some(9));
    desk.it.say(Reply::Saved { window, id });
    assert_eq!(desk.status(), "Brouillon gardé.");

    let mut stored: dto::Draft = serde_json::from_value(serde_json::json!({
        "id": 9, "account": 1, "to": "a@exemple.fr", "cc": "", "bcc": "", "subject": "",
        "body": text, "in_reply_to": null, "references": [], "sign": true, "attachments": [],
        "updated_at": 1, "label": "x"
    }))
    .unwrap();
    stored.body.clone_from(&text);
    desk.it.answer_drafts(std::slice::from_ref(&stored));
    desk.click("Reprendre");
    desk.it.answer_drafts(&[stored]);
    assert_eq!(desk.compose().text, text);
    assert_eq!(desk.compose().draft, id);
    assert!(
        desk.it.shell.writes_under(),
        "revenu ailleurs que sous son message"
    );
    // Relu sans y toucher, il est déjà rangé.
    desk.play(Vec::new());
    desk.press(egui::Key::Escape);
    assert!(desk.it.shell.compose.is_none() && desk.kept().is_empty());
}

#[test]
fn an_answer_nobody_wrote_leaves_nothing() {
    let mut desk = Desk::new();
    desk.press(super::super::REPLY_KEY);
    assert!(desk.it.shell.compose.is_some());
    desk.it.take();
    desk.press(egui::Key::Escape);
    assert!(desk.it.shell.compose.is_none() && desk.kept().is_empty());
}

#[test]
fn opening_another_message_keeps_the_one_being_written() {
    let mut desk = Desk::new();
    desk.it.shell.start_reply(false);
    desk.compose().text = "trois paragraphes".to_owned();
    // Le même message : rien ne bouge.
    desk.it.shell.open_message(1, false);
    assert!(desk.it.shell.writes_under() && desk.kept().is_empty());
    desk.it.shell.open_message(2, false);
    assert!(desk.it.shell.compose.is_none());
    assert_eq!(desk.kept()[0].text, "trois paragraphes");
    // Son message disparaît de la liste : la réponse reste à l'écran.
    // À toute largeur, et le curseur ne bouge pas.
    for width in [1_280.0, 700.0] {
        let mut desk = Desk::new();
        desk.size.x = width;
        desk.it.shell.reader_front = true;
        desk.it.shell.start_reply(false);
        desk.play(Vec::new());
        let focused = desk.ctx.memory(|it| it.focused());
        assert!(focused.is_some());
        desk.it.shell.close_message();
        assert!(says(&desk.play(Vec::new()), "Envoyer"), "{width}");
        assert_eq!(desk.ctx.memory(|it| it.focused()), focused, "{width}");
    }
}

/// Les touches du lecteur visent le message : rien quand une page ou une rédaction le cache.
#[test]
fn the_reader_keys_wait_until_the_message_is_back() {
    let mut desk = Desk::new();
    desk.it.shell.has_layout = true;
    let turned = |desk: &mut Desk| {
        desk.ctx.memory_mut(|it| it.stop_text_input());
        let before = desk.it.shell.page.mode;
        desk.press(crate::parts::LAYOUT_KEY);
        desk.it.shell.page.mode != before
    };
    assert!(turned(&mut desk), "le contrôle : la touche répond");
    desk.it.shell.show_page(super::super::pages::Tab::General);
    assert!(!turned(&mut desk), "sous les paramètres");
    desk.it.shell.leave_page();
    desk.it.shell.ask_to_pick();
    assert!(!turned(&mut desk), "sous ce qu'on choisit");
    desk.it.shell.stop_picking();
    desk.it.shell.start_compose();
    desk.play(Vec::new());
    assert!(!turned(&mut desk), "sous la rédaction");
}

/// Quitter est devenu un clic : la pièce qui arrivait encore ne doit pas y rester.
#[test]
fn a_piece_on_its_way_joins_the_message_left_meanwhile() {
    for arrives in [true, false] {
        let mut desk = Desk::new();
        desk.it.shell.compose = Some(written("avec sa pièce", None, 5));
        desk.it.shell.flight.attach(5);
        desk.it.shell.open_message(2, false);
        assert!(desk.kept().is_empty(), "rangé sans sa pièce");
        assert!(desk.it.shell.writing.is_waiting());
        // Une autre rédaction est ouverte : la pièce n'y va pas.
        desk.it.shell.compose = Some(written("autre", None, 6));
        desk.it.say(if arrives {
            Reply::Attached {
                window: 5,
                attached: piece("devis.pdf"),
            }
        } else {
            Reply::AttachFailed {
                window: 5,
                message: "devis.pdf : lecture refusée".to_owned(),
                transport: false,
            }
        });
        let kept = desk.kept();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text, "avec sa pièce");
        assert_eq!(kept[0].attachments.len(), usize::from(arrives));
        assert!(desk.compose().attachments.is_empty() && desk.compose().missing.is_empty());
        assert_eq!(desk.status().contains("devis.pdf"), !arrives);
    }
}

#[test]
fn chosen_files_go_to_the_message_that_asked_for_them() {
    let asks = |open: u64| {
        let mut desk = Desk::new();
        desk.it.shell.compose = Some(written("bonjour", None, open));
        let (tell, told) = channel();
        desk.it.shell.writing.picking = Some((5, told));
        desk.it.shell.take_picked();
        assert!(
            desk.it.shell.writing.picking.is_some(),
            "le choix est abandonné"
        );
        tell.send(vec![std::path::PathBuf::from("devis.pdf")])
            .unwrap();
        desk.it.shell.take_picked();
        let asked = desk.it.take();
        let joined = asked
            .iter()
            .any(|it| matches!(it, Request::Attach { window: 5, .. }));
        (joined, desk.status().contains("pas joints"))
    };
    assert_eq!(asks(5), (true, false));
    assert_eq!(asks(6), (false, true));
}

#[test]
fn a_thrown_message_comes_back_and_leaves_no_draft_behind() {
    let mut desk = Desk::new();
    desk.it.shell.compose = Some(written("à jeter", Some(7), 5));
    desk.click("Jeter le brouillon");
    assert!(desk.it.shell.compose.is_none());
    let deleted = |desk: &Desk, id: i64| {
        let mut asked = desk.it.take().into_iter();
        asked.any(|it| matches!(it, Request::DeleteDraft { id: it } if it == id))
    };
    assert!(deleted(&desk, 7));
    // Un enregistrement voyageait encore : sa ligne s'en va aussi.
    let id = Some(8);
    desk.it.say(Reply::Saved { window: 5, id });
    assert!(deleted(&desk, 8));
    desk.click("Annuler");
    assert_eq!(desk.compose().text, "à jeter");
    assert_eq!(
        desk.compose().draft,
        None,
        "il écraserait une ligne effacée"
    );
    desk.press(egui::Key::Escape);
    assert_eq!(desk.kept()[0].text, "à jeter");
}

#[test]
fn a_letter_beside_the_text_files_nothing() {
    let mut desk = Desk::new();
    desk.it.shell.start_reply(false);
    desk.play(Vec::new());
    // Le focus a quitté le texte.
    for it in [moving::ARCHIVE_KEY, moving::TRASH_KEY, egui::Key::J] {
        desk.ctx.memory_mut(|it| it.stop_text_input());
        desk.it.take();
        desk.press(it);
        assert!(desk.it.shell.compose.is_some(), "{it:?}");
        let asked = desk.it.take();
        let acts = asked
            .iter()
            .any(|it| matches!(it, Request::Moves(_) | Request::Open { .. }));
        assert!(!acts, "{it:?} : {asked:?}");
    }
}

/// Le curseur posé à l'ouverture ne déroule pas le carnet ; un clic dans le champ, si.
#[test]
fn the_address_book_waits_for_a_click_or_a_letter() {
    let asked = |desk: &Desk| {
        let mut asked = desk.it.take().into_iter();
        asked.find_map(|it| match it {
            Request::Complete { prefix, .. } => Some(prefix),
            _ => None,
        })
    };
    let mut desk = Desk::new();
    let texts = desk.click("Écrire");
    assert_eq!(asked(&desk), None);
    // Le curseur y est pourtant.
    desk.play(vec![egui::Event::Text("mar".to_owned())]);
    assert_eq!(desk.compose().to, "mar");
    assert_eq!(asked(&desk), Some("mar".to_owned()));

    let mut desk = Desk::new();
    desk.click("Écrire");
    let at = place(&texts, "À") + egui::vec2(120.0, 0.0);
    desk.play(click(at));
    assert_eq!(asked(&desk), Some(String::new()));
}

#[test]
fn a_cancelled_answer_comes_back_under_its_message() {
    let mut desk = Desk::new();
    desk.it.shell.start_reply(false);
    let window = desk.compose().window;
    desk.it.shell.flight.send(window, None);
    desk.it.shell.sending = desk.it.shell.compose.clone();
    desk.it.say(Reply::Queued(Box::new(dto::Queued {
        id: 3,
        size: 1,
        recipients: Vec::new(),
        hold: 10,
    })));
    assert!(desk.it.shell.compose.is_none());
    desk.it.say(Reply::Cancelled {
        id: 3,
        cancelled: true,
        draft: None,
        missing: Vec::new(),
    });
    assert!(desk.it.shell.writes_under());
}

#[test]
fn a_signature_being_written_asks_before_another_message_opens() {
    let mut desk = Desk::new();
    let mut editor = crate::signature::Editor::new(1, None);
    desk.it.shell.editor = Some(crate::signature::Editor::new(1, None));
    // Le contrôle : intacte, elle laisse la place.
    desk.it.shell.open_message(2, false);
    assert!(desk.it.shell.editor.is_none() && desk.it.shell.selected == Some(2));
    editor.type_in_the_middle('é');
    desk.it.shell.editor = Some(editor);
    desk.it.shell.open_message(1, false);
    assert_eq!(desk.it.shell.selected, Some(2));
    assert!(says(&desk.play(Vec::new()), "Abandonner"));
    desk.click("Abandonner");
    assert!(desk.it.shell.editor.is_none());
}

/// L'envoi a son propre fil : cliqué pendant que la signature s'enregistre, il partait avec l'ancienne.
#[test]
fn nothing_is_sent_while_the_signature_is_being_stored() {
    let sent = |desk: &Desk| {
        let asked = desk.it.take();
        asked.iter().any(|it| matches!(it, Request::Send(_)))
    };
    let mut desk = Desk::new();
    desk.it.shell.compose = Some(written("bonjour", None, 5));
    let mut editor = crate::signature::Editor::new(1, None);
    editor.type_in_the_middle('é');
    desk.it.shell.editor = Some(editor);
    desk.click("Enregistrer");
    let asked = desk.it.take();
    assert!(
        asked
            .iter()
            .any(|it| matches!(it, Request::SetSignature { .. }))
    );
    // Tout ce qui ramenait à la rédaction.
    desk.press(egui::Key::Escape);
    desk.click("Annuler");
    desk.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    assert!(desk.it.shell.editor.is_some() && !sent(&desk));

    // Le contrôle : rangée, le même geste envoie.
    desk.it.say(Reply::Signature {
        account: 1,
        found: None,
    });
    desk.play_still();
    desk.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    assert!(sent(&desk));
}

/// Un fichier déposé pendant que son message part disparaissait avec la fenêtre, sans un mot.
#[test]
fn a_file_dropped_on_a_leaving_message_is_refused_aloud() {
    for leaving in [true, false] {
        let mut desk = Desk::new();
        desk.it.shell.compose = Some(written("bonjour", None, 5));
        if leaving {
            desk.it.shell.flight.send(5, None);
        }
        desk.it
            .shell
            .join(5, vec![std::path::PathBuf::from("devis.pdf")]);
        let asked = desk.it.take();
        let joined = asked.iter().any(|it| matches!(it, Request::Attach { .. }));
        assert_eq!(joined, !leaving);
        assert_eq!(desk.it.shell.flight.awaited(5), usize::from(!leaving));
        assert_eq!(desk.it.shell.status.is_some(), leaving);
        if leaving {
            assert!(desk.status().contains("pas joints"));
        }
    }
}

/// L'annulation répond avant l'envoi, qui a son fil : le service a rendu le message sans dire à quoi il
/// répondait, et la réponse s'ouvrait en plein volet.
#[test]
fn an_answer_cancelled_before_it_is_queued_comes_back_under_its_message() {
    for same in [true, false] {
        let mut desk = Desk::new();
        desk.it.shell.start_reply(false);
        let compose = desk.it.shell.compose.take().unwrap();
        desk.it.shell.flight.send(compose.window, None);
        desk.it.shell.sending = Some(compose);
        let draft: dto::Draft = serde_json::from_value(serde_json::json!({
            "id": 8, "account": 1, "to": "b@exemple.invalid", "cc": "", "bcc": "", "subject": "",
            "body": "rendu", "in_reply_to": null, "references": [], "sign": true,
            "attachments": [], "updated_at": 1, "label": "",
        }))
        .unwrap();
        desk.it.say(Reply::Cancelled {
            // Un autre envoi, plus ancien : celui qui part n'a rien à lui prêter.
            id: if same { 3 } else { 2 },
            cancelled: true,
            draft: Some(Box::new(draft)),
            missing: Vec::new(),
        });
        assert_eq!(desk.compose().text, "rendu");
        desk.it.say(Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: Vec::new(),
            hold: 10,
        })));
        assert_eq!(desk.compose().text, "rendu");
        assert_eq!(desk.it.shell.writes_under(), same);
    }
}

/// Les phrases du pied poussaient « Jeter le brouillon » hors du volet : tout ce qui se clique reste
/// dedans, sans se chevaucher, à toutes les largeurs où l'on écrit.
#[test]
fn everything_under_the_text_stays_inside_the_pane() {
    type Setting = fn(&mut Shell, &mut Compose);
    let states: [(&str, Setting); 7] = [
        ("ordinaire", |_, _| ()),
        ("sans destinataire", |_, draft| draft.to.clear()),
        ("pièce perdue", |_, draft| {
            draft.missing = vec!["devis des travaux de la toiture et de la façade.pdf".to_owned()];
        }),
        ("dix pièces perdues", |_, draft| {
            draft.missing = (0..10).map(|it| format!("pièce {it}.pdf")).collect();
        }),
        ("relu en partie", |_, draft| {
            draft.missing = vec![dto::PARTLY_READ.to_owned()];
        }),
        ("pièces en route", |shell, draft| {
            shell.flight.attach(draft.window);
            shell.flight.attach(draft.window);
        }),
        ("pièce jointe", |_, draft| {
            let mut it = piece("compte rendu de la réunion du conseil d'administration, juin.pdf");
            it.size = 3_400_000;
            draft.attachments = vec![*it];
        }),
    ];
    let mut wrong = Vec::new();
    let sizes = [
        (720.0, 420.0),
        (800.0, 500.0),
        (1_060.0, 420.0),
        (1_060.0, 700.0),
        (1_100.0, 600.0),
        (1_280.0, 800.0),
        (1_920.0, 1_080.0),
    ];
    for (width, height) in sizes {
        for read in [false, true] {
            for under in [false, true] {
                // Les polices du système, et des lignes plus hautes que les leurs.
                let tall = states.iter().flat_map(|it| [(it, 0.0), (it, 4.0)]);
                for ((name, set), spacing) in tall {
                    let mut desk = Desk::new();
                    desk.ctx = system_fonts(spacing);
                    desk.size = egui::vec2(width, height);
                    let shell = &mut desk.it.shell;
                    shell.reader_front = true;
                    shell.accounts[0].address =
                        Some("association.du.quartier@longue-adresse.invalid".to_owned());
                    shell.accounts.push(dto::Account {
                        id: 2,
                        name: "compte-b".to_owned(),
                        address: Some("autre@exemple.invalid".to_owned()),
                        can_send: true,
                        enabled: true,
                    });
                    if read {
                        shell.signatures.insert(1, None);
                    }
                    let mut draft = written("Bonjour", None, 5);
                    draft.under = under.then_some(1);
                    set(shell, &mut draft);
                    shell.compose = Some(draft);
                    let texts = desk.play_still();
                    let at =
                        format!("{width} × {height}, lue {read}, sous {under}, {name}, +{spacing}");
                    if !says(&texts, "Jeter le brouillon") {
                        wrong.push(format!("{at} : « Jeter le brouillon » n'est pas peint"));
                    }
                    let inside = egui::Rect::from_min_max(
                        egui::Pos2::ZERO,
                        egui::pos2(width - EDGE, height - EDGE),
                    );
                    let foot = foot_of(&desk, &texts);
                    for (label, rect) in &foot {
                        if !inside.contains_rect(*rect) {
                            wrong.push(format!("{at} : « {label} » dépasse, {rect:?}"));
                        }
                        let over = foot
                            .iter()
                            .any(|it| it.0 != *label && it.1.shrink(1.0).intersects(*rect));
                        if over {
                            wrong.push(format!("{at} : « {label} » en couvre un autre"));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Un contexte avec les polices de l'application, et tant de points de plus entre deux lignes.
fn system_fonts(spacing: f32) -> egui::Context {
    let ctx = egui::Context::default();
    crate::theme::install(&ctx);
    ctx.all_styles_mut(|it| it.spacing.extra_text_line_spacing = spacing);
    ctx
}

/// Le corps se comptait en lignes d'une hauteur supposée : avec une police plus haute, une barre
/// défilait sur rien et la signature sortait de la vue.
#[test]
fn the_text_scrolls_only_when_there_is_something_to_scroll() {
    let long = "mot ".repeat(400);
    let many = "ligne\n".repeat(80);
    let signatures = [
        None,
        Some("Cordialement".to_owned()),
        Some("Cordialement,\n\nCamille Dupont\nAssociation du quartier".to_owned()),
        Some("mot ".repeat(60)),
        Some(many.clone()),
    ];
    let mut wrong = Vec::new();
    for spacing in [0.0, 2.0, 5.0] {
        for (width, height) in [(1_060.0, 600.0), (1_280.0, 1_000.0), (1_920.0, 1_080.0)] {
            for signature in &signatures {
                for text in ["", "Bonjour", &long, &many] {
                    let mut desk = Desk::new();
                    desk.ctx = system_fonts(spacing);
                    desk.size = egui::vec2(width, height);
                    let shell = &mut desk.it.shell;
                    shell.reader_front = true;
                    let signed = signature.as_deref().map(mailhtml::rich::Document::plain);
                    shell.signatures.insert(1, signed);
                    shell.compose = Some(Compose {
                        sign: true,
                        ..written(text, None, 5)
                    });
                    let texts = desk.play_still();
                    let bars = bars_of(&desk);
                    let full = *text == many || signature.as_ref() == Some(&many);
                    let sign = signature.as_ref().map_or(0, String::len);
                    let at = format!(
                        "+{spacing}, {width} × {height}, signature de {sign}, texte de {}",
                        text.len()
                    );
                    // Un long paragraphe tient ou non selon la largeur : à egui de le dire.
                    if *text != long && (bars > 0) != full {
                        wrong.push(format!("{at} : {bars} barres"));
                    }
                    if !full && text.len() < 10 && signature.as_deref() == Some("Cordialement") {
                        let last = place(&texts, "Cordialement").y;
                        let foot = place(&texts, "Signature").y;
                        // Au bout de la place, et pas dessous.
                        if !(14.0..45.0).contains(&(foot - last)) {
                            wrong.push(format!("{at} : signature à {last}, bas à {foot}"));
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Combien de barres de défilement au bord droit de la fenêtre, où l'on écrit.
fn bars_of(desk: &Desk) -> usize {
    let wide = desk.ctx.global_style().spacing.scroll.bar_width;
    desk.ctx.viewport(|it| {
        let layers = it.prev_pass.widgets.layers();
        let all = layers.flat_map(|(_, all)| all);
        all.filter(|it| it.sense.senses_drag() && it.rect.width() <= wide)
            .filter(|it| it.rect.height() > wide && it.rect.left() > desk.size.x - 80.0)
            .count()
    })
}

/// Les boutons du bas de la rédaction, et leur place.
fn foot_of(desk: &Desk, texts: &[(String, egui::Pos2)]) -> Vec<(String, egui::Rect)> {
    let wanted = [
        "Envoyer",
        "Joindre un fichier",
        "Plus",
        "Jeter le brouillon",
        "Retirer",
        "Continuer sans",
        "J'ai vérifié",
    ];
    // La part visible : ce qui défile est coupé par son cadre.
    let all: Vec<egui::Rect> = desk.ctx.viewport(|it| {
        let layers = it.prev_pass.widgets.layers();
        let all = layers.flat_map(|(_, all)| all);
        all.filter(|it| it.sense.senses_click())
            .map(|it| it.interact_rect)
            .collect()
    });
    let place = |label: &&str| {
        // Le message au-dessus a son propre « Plus » : celui du bas est le plus bas.
        let named = texts.iter().filter(|it| it.0 == **label);
        let at = named.max_by(|a, b| a.1.y.total_cmp(&b.1.y))?.1;
        let around = all.iter().filter(|it| it.contains(at));
        let rect = around.min_by(|a, b| a.area().total_cmp(&b.area()))?;
        Some(((**label).to_owned(), *rect))
    };
    wanted.iter().filter_map(place).collect()
}
