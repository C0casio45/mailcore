//! Les écrans de la fenêtre, passés au contrôle de [`crate::feedback`].

#![allow(clippy::unwrap_used)]

use super::answers::{Played, written};
use super::moving::Offer;
use super::moving::tests::{played, row};
use super::pages::Tab;
use super::*;
use crate::feedback::check_in;

/// La fenêtre entière, comme `Shell::ui` la dessine, service muet.
fn window(name: &str, path: &[&str], set: impl Fn(&mut Shell)) {
    window_in(egui::vec2(1_280.0, 1_000.0), name, path, set);
}

fn window_in(size: egui::Vec2, name: &str, path: &[&str], set: impl Fn(&mut Shell)) {
    check_in(size, name, path, || {
        let mut it = played();
        it.shell.message = None;
        set(&mut it.shell);
        move |ui: &mut egui::Ui| {
            let ctx = ui.ctx().clone();
            it.shell.panes(ui);
            it.shell.source_window(&ctx);
            it.shell.link_window(&ctx);
            it.shell.closing_window(&ctx);
        }
    });
}

/// Un message ouvert, avec un échange, un lien et des destinataires.
fn open(shell: &mut Shell) {
    let mut message = tests::opened(
        "a@exemple.invalid",
        Some("Claire Fontaine"),
        &[
            "moi@exemple.invalid",
            "b@exemple.invalid",
            "c@exemple.invalid",
        ],
        "Bonjour, voici le corps.",
    );
    message.row.id = 2;
    message.folders = Vec::new();
    message.attachments = [
        ("devis.pdf", "application/pdf"),
        ("notes.txt", "text/plain"),
    ]
    .map(|(name, mime)| dto::Attachment {
        name: Some(name.to_owned()),
        mime: mime.to_owned(),
        size: 1_000,
        content_id: None,
    })
    .into();
    shell.parts.reset(2, &message.attachments, &[]);
    shell.thread = (2..=4).map(row).collect();
    shell.selected = Some(2);
    shell.message = Some(Box::new(message));
}

#[test]
fn the_list_answers() {
    window("liste", &[], |shell| shell.close_message());
}

#[test]
fn an_open_message_answers() {
    window("message", &[], open);
}

#[test]
fn the_menus_of_a_message_answer() {
    window("menu Plus", &["Plus"], open);
    window("choix du dossier", &["Déplacer"], open);
}

/// La ligne que désigne le clavier, dans le choix du dossier, répond par son fond, comme une entrée
/// choisie de n'importe quelle liste : au survol, puis à l'appui.
#[test]
fn the_current_folder_of_the_chooser_changes_its_ground() {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut it = played();
        it.shell.message = None;
        open(&mut it.shell);
        let size = egui::vec2(1_280.0, 1_000.0);
        let draw = move |ui: &mut egui::Ui| {
            it.shell.panes(ui);
        };
        let mut probe = crate::feedback::Probe::new(theme, size, draw);
        probe.click("Déplacer");
        let rect = probe.button("Entrée");
        let press = crate::settle::tests::mouse(rect.center(), true);
        let mut ground = |events| probe.look(rect, events).0.grounds[0].1;
        let rest = ground(vec![egui::Event::PointerGone]);
        let over = ground(vec![egui::Event::PointerMoved(rect.center())]);
        let down = ground(press);
        let gaps = [(rest, over), (over, down)].map(|it| crate::feedback::gap(it.0, it.1));
        assert!(gaps.iter().all(|it| *it >= 3.0), "{theme:?} : {gaps:.1?}");
    }
}

#[test]
fn the_choice_of_several_messages_answers() {
    window("choisir", &[], |shell| {
        shell.close_message();
        shell.pick(3);
        shell.pick(5);
    });
}

#[test]
fn writing_answers() {
    let compose = |shell: &mut Shell| {
        shell.close_message();
        shell.accounts[0].address = Some("moi@exemple.invalid".to_owned());
        shell.accounts.push(dto::Account {
            id: 2,
            name: "compte-b".to_owned(),
            address: Some("autre@exemple.invalid".to_owned()),
            can_send: true,
            enabled: true,
        });
        shell.open_compose(written("Bonjour", None, 1));
    };
    window("écrire", &[], compose);
    window("écrire, menu Plus", &["Plus"], compose);
    window("écrire, compte", &["compte-1 moi@exemple.invalid"], compose);
    // La signature du compte est connue : sa case, son aperçu, et l'entrée du menu s'allume.
    let signed = |shell: &mut Shell| {
        let mut draft = written("Bonjour", None, 1);
        draft.attachments = vec![dto::Attached {
            filename: "devis.pdf".to_owned(),
            blob: "0".repeat(64),
            size: 1_000,
        }];
        shell.close_message();
        shell
            .signatures
            .insert(1, Some(mailhtml::rich::Document::plain("Cordialement")));
        shell.open_compose(draft);
    };
    window("écrire, signature", &[], signed);
    window("écrire, signature, menu Plus", &["Plus"], signed);
    window("écrire, pièce perdue", &[], |shell| {
        let mut draft = written("Bonjour", None, 1);
        draft.missing = vec!["devis.pdf".to_owned()];
        shell.close_message();
        shell.open_compose(draft);
    });
    window("répondre", &[], |shell| {
        open(shell);
        shell.start_reply(false);
    });
}

fn outgoing(id: i64, state: &str, resendable: bool) -> dto::Outgoing {
    serde_json::from_value(serde_json::json!({
        "id": id, "account": 1, "sender": "a@exemple.invalid", "recipients": ["b@exemple.invalid"],
        "state": state, "doubtful": state == "committing", "attempts": 1, "queued_at": 1,
        "last_error": "Refusé.", "resendable": resendable,
    }))
    .unwrap()
}

#[test]
fn what_leaves_and_what_waits_answers() {
    window("boîte d'envoi", &[], |shell| {
        shell.close_message();
        shell.view = View::Outbox;
        shell.outbox = vec![
            outgoing(1, "queued", false),
            outgoing(2, "committing", false),
            outgoing(3, "failed", true),
            outgoing(4, "sent", false),
        ];
    });
    window("brouillons", &[], |shell| {
        shell.close_message();
        shell.view = View::Drafts;
        shell.unsaved = vec![written("perdu", None, 9)];
        shell.drafts = vec![
            serde_json::from_value(serde_json::json!({
                "id": 4, "account": 1, "to": "b@exemple.invalid", "cc": "", "bcc": "",
                "subject": "Devis", "body": "x", "attachments": [], "updated_at": 1,
                "label": "Devis",
            }))
            .unwrap(),
        ];
    });
}

#[test]
fn the_bottom_of_the_window_answers() {
    for (name, offer) in [
        (
            "annuler un geste",
            Offer::Undo {
                gesture: 1,
                hold: 7,
            },
        ),
        ("voir l'entretien", Offer::Attention),
        ("reprendre", Offer::Draft { id: 3, under: None }),
        ("voir la boîte d'envoi", Offer::Outbox),
        ("reprendre le jeté", Offer::Thrown),
    ] {
        window(name, &[], move |shell| {
            shell.close_message();
            shell.say(theme::Tone::Attention, "Une phrase.");
            shell.offer = Some(offer);
        });
    }
    window("annuler l'envoi, tâche en cours", &[], |shell| {
        shell.close_message();
        shell.say(theme::Tone::Done, "Il partira bientôt.");
        shell.cancellable = Some(3);
        shell.jobs = vec![
            serde_json::from_value(serde_json::json!({
                "id": 1, "kind": "sync", "state": "running", "done": 1, "total": 2,
                "queued_at": 1, "fraction": 0.5,
            }))
            .unwrap(),
        ];
    });
    window("hors ligne", &[], |shell| {
        shell.close_message();
        shell.offline = Some("connexion refusée".to_owned());
    });
}

#[test]
fn the_pages_answer() {
    for tab in [
        Tab::General,
        Tab::Accounts,
        Tab::Filters,
        Tab::Keyboard,
        Tab::Upkeep,
    ] {
        window(&format!("{tab:?}"), &[], move |shell| shell.show_page(tab));
    }
}

/// « Entretien » quand il y a de quoi faire : un rangement refusé, une relève ratée, un import.
#[test]
fn the_upkeep_with_something_to_do_answers() {
    window("entretien chargé", &[], |shell| {
        shell.show_page(Tab::Upkeep);
        shell.moving.attention = vec![
            serde_json::from_value(serde_json::json!({
                "id": 1, "folder": 1, "message": 2, "state": "refused", "target": 5,
                "in_progress": false, "cancellable": true, "retryable": true, "asked_at": 1,
                "last_error": "Refusé.", "subject": "Devis", "from_addr": "a@exemple.invalid",
            }))
            .unwrap(),
        ];
        shell.jobs = vec![
            serde_json::from_value(serde_json::json!({
                "id": 1, "kind": "sync", "state": "failed", "done": 1, "total": 2,
                "queued_at": 1, "finished_at": 2, "message": "refus",
            }))
            .unwrap(),
        ];
        shell.sources = vec![dto::Source {
            id: 0,
            path: "profil".to_owned(),
        }];
        shell.cache_host = Some("demon.invalid".to_owned());
    });
}

#[test]
fn the_source_window_answers() {
    window("source", &[], |shell| {
        open(shell);
        shell.open_source(crate::worker::SourceOf::Message(2), "Le sujet".to_owned());
    });
}

/// La source arrivée : tout ce qu'elle a en plus est du texte à sélectionner.
#[test]
fn the_source_that_arrived_answers() {
    window("source arrivée", &[], |shell| {
        open(shell);
        shell.open_source(crate::worker::SourceOf::Message(2), "Le sujet".to_owned());
        shell.source.as_mut().unwrap().found = Some(dto::MessageSource {
            headers: "Subject: devis\r\nFrom: a@exemple.invalid\r\n".to_owned(),
            body: "Bonjour".to_owned(),
            total: 60,
            headers_truncated: false,
            body_truncated: false,
            invalid_sequences: 0,
            escaped_controls: 0,
        });
    });
}

#[test]
fn a_message_that_is_long_or_refused_answers() {
    window("message long", &[], |shell| {
        open(shell);
        shell.body = mailhtml::blocks::blocks("<p>un</p><p>deux</p><p>trois</p>");
        shell.body_shown = 1;
    });
    window("message refusé", &[], |shell| {
        shell.close_message();
        shell.selected = Some(2);
        shell.open_error = Some("le service n'a pas répondu".to_owned());
        shell.page_refused = Some("la base est occupée".to_owned());
    });
}

#[test]
fn the_folders_of_an_account_unfolded_answer() {
    window("compte déplié", &[], |shell| {
        shell.close_message();
        let keys: Vec<String> = shell.side.iter().map(|it| it.key.clone()).collect();
        for key in keys {
            shell.folds.toggle(&key);
        }
        shell.lay_the_column();
    });
}

#[test]
fn a_folder_search_and_its_lines_answer() {
    let _: fn() -> Played = played;
    window("recherche", &[], |shell| {
        shell.close_message();
        shell.query = "sujet".to_owned();
    });
}

/// Des résultats, dans un ordre puis dans l'autre, et rien du tout par date.
#[test]
fn results_and_their_order_answer() {
    for (name, newest, ids) in [
        ("résultats", false, 3),
        ("résultats par date", true, 3),
        ("rien par date", true, 0),
    ] {
        window(name, &[], move |shell| {
            shell.close_message();
            shell.query = "sujet".to_owned();
            shell.searched = "sujet".to_owned();
            shell.found.newest = newest;
            shell.show_results((1..=ids).map(row).collect());
        });
    }
}

/// Une petite fenêtre a ses propres boutons : le retour, et la colonne qui flotte.
#[test]
fn a_small_window_answers() {
    let small = egui::vec2(620.0, 700.0);
    window_in(small, "petite, liste", &[], |shell| shell.close_message());
    window_in(small, "petite, dossiers", &["compte-15"], |shell| {
        shell.close_message();
    });
    window_in(small, "petite, message", &[], open);
    window_in(small, "petite, réglages", &[], |shell| {
        shell.show_page(Tab::General);
    });
}

#[test]
fn many_recipients_and_trackers_answer() {
    let crowded = |shell: &mut Shell| {
        open(shell);
        let message = shell.message.as_mut().unwrap();
        message.to = (0..8).map(|it| format!("n{it}@exemple.invalid")).collect();
        message.html = Some(
            serde_json::from_value(serde_json::json!({
                "html": "<p>Bonjour</p>", "truncated": false, "csp": "", "sandbox": "",
                "blocked_images": 2, "remote_resources": 2,
                "trackers": [{ "kind": "pixel", "host": "suivi.exemple.fr" }],
            }))
            .unwrap(),
        );
    };
    window("destinataires, traceurs", &[], crowded);
    window("destinataires dépliés", &["+5 autres"], crowded);
}

#[test]
fn the_closing_question_answers() {
    window("fermer", &[], |shell| {
        open(shell);
        shell.parts.pretend_saving(7, &["devis.pdf"]);
        shell.pretend_closing();
    });
}

/// Un lien écrit dans un message en texte : la main, et un voile quand on le presse.
#[test]
fn a_link_in_a_text_answers() {
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        let mut blocks = mailhtml::blocks::blocks(
            "<p>Voir <a href=\"https://a.example/\">le long texte de ce lien</a> ici</p>",
        );
        let block = blocks.swap_remove(0);
        let mut probe = crate::feedback::Probe::new(theme, egui::vec2(600.0, 200.0), move |ui| {
            paragraph(ui, &block, None, false, 0.0);
        });
        assert_eq!(probe.link_answers(egui::pos2(110.0, 10.0)), (true, true));
        // À côté du lien, le texte se sélectionne et ne prétend pas se cliquer.
        assert!(!probe.link_answers(egui::pos2(15.0, 10.0)).0);
    }
}

/// Sélectionner du texte à travers un lien ne le presse pas. Un vrai appui, si.
#[test]
fn a_link_crossed_by_a_selection_is_not_veiled() {
    use crate::settle::tests::mouse;
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        // Un clic qui dure plus longtemps n'en est plus un : le temps ne doit pas trancher ici.
        let veils = |events: &[Vec<egui::Event>]| {
            let mut blocks = mailhtml::blocks::blocks(
                "<p>Voir <a href=\"https://a.example/\">le long texte de ce lien</a> ici</p>",
            );
            let block = blocks.swap_remove(0);
            let ctx = egui::Context::default();
            theme::install(&ctx);
            ctx.set_theme(theme);
            let veil = theme::accent(&ctx).gamma_multiply(0.2);
            let mut time = 10.0;
            let mut seen = 0;
            let still = std::iter::once(Vec::new());
            let all = still.clone().chain(events.iter().cloned()).chain(still);
            for events in all {
                time += 0.05;
                let input = egui::RawInput {
                    time: Some(time),
                    events,
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 200.0),
                    )),
                    ..egui::RawInput::default()
                };
                let output = ctx.run_ui(input, |ui| {
                    paragraph(ui, &block, None, false, 0.0);
                });
                let is_veil = |it: &&egui::epaint::ClippedShape| matches!(&it.shape, egui::Shape::Rect(it) if it.fill == veil);
                seen = output.shapes.iter().filter(is_veil).count();
                output.drop_without_applying_deltas();
            }
            seen
        };
        let moved = |x| vec![egui::Event::PointerMoved(egui::pos2(x, 10.0))];
        let press = |x| mouse(egui::pos2(x, 10.0), true);
        // Du texte jusqu'au lien, puis d'un bout à l'autre du lien.
        assert_eq!(
            veils(&[moved(15.0), press(15.0), moved(60.0), moved(110.0)]),
            0
        );
        assert_eq!(veils(&[moved(60.0), press(60.0), moved(110.0)]), 0);
        // Un appui, et le tremblement de la main n'y change rien.
        assert_eq!(veils(&[moved(110.0), press(110.0)]), 1);
        assert_eq!(veils(&[moved(110.0), press(110.0), moved(112.0)]), 1);
    }
}

/// Les étiquettes de la recherche, leurs menus, et « Préciser » page par page.
#[test]
fn the_labels_of_a_search_answer() {
    let shown = |shell: &mut Shell| super::refine_tests::labels_on(shell, false);
    window("étiquettes", &[], shown);
    window("étiquette, menu", &["De : Claire Fontaine"], shown);
    window("préciser", &["Préciser"], shown);
    for kind in [
        "Une personne",
        "Une période",
        "Une pièce jointe",
        "Un dossier",
    ] {
        window(&format!("préciser, {kind}"), &["Préciser", kind], shown);
    }
    window("suite refusée", &[], |shell| {
        super::refine_tests::labels_on(shell, true);
    });
    window("recherches récentes", &[], |shell| {
        super::refine_tests::labels_on(shell, false);
        shell.clear_search();
        shell.focus_search = true;
    });
}
