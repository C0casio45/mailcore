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
        "a@exemple.fr",
        Some("Claire Fontaine"),
        &["moi@exemple.fr", "b@exemple.fr", "c@exemple.fr"],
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
        shell.accounts.push(dto::Account {
            id: 2,
            name: "compte-b".to_owned(),
            address: Some("autre@exemple.fr".to_owned()),
            can_send: true,
            enabled: true,
        });
        shell.open_compose(written("Bonjour", None, 1));
    };
    window("écrire", &[], compose);
    window("écrire, menu Plus", &["Plus"], compose);
    window("écrire, compte", &["compte-1 moi@exemple.fr"], compose);
    window("répondre", &[], |shell| {
        open(shell);
        shell.start_reply(false);
    });
}

fn outgoing(id: i64, state: &str, resendable: bool) -> dto::Outgoing {
    serde_json::from_value(serde_json::json!({
        "id": id, "account": 1, "sender": "a@exemple.fr", "recipients": ["b@exemple.fr"],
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
                "id": 4, "account": 1, "to": "b@exemple.fr", "cc": "", "bcc": "",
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

#[test]
fn the_source_window_answers() {
    window("source", &[], |shell| {
        open(shell);
        shell.open_source(crate::worker::SourceOf::Message(2), "Le sujet".to_owned());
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

/// Une petite fenêtre a ses propres boutons : le retour, et la colonne qui flotte.
#[test]
fn a_small_window_answers() {
    let small = egui::vec2(620.0, 700.0);
    window_in(small, "petite, liste", &[], |shell| shell.close_message());
    window_in(small, "petite, dossiers", &["compte-15"], |shell| {
        shell.close_message();
    });
    window_in(small, "petite, message", &[], open);
}
