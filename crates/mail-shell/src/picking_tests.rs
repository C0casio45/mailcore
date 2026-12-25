//! Ce qui se choisit, ce qui part, et ce qui revient.

#![allow(clippy::unwrap_used)]

use mailapi::filing::{FiledTo, Origin, Receipt, Refusal, Role, Target, Undecided, Undone};

use super::super::moving::Offer;
use super::super::moving::tests::{
    age_the_undo, failed, filed, ids, moves, nothing, nothing_undone, place, played, receipt, row,
    said, undone,
};
use super::super::writing::tests::{Desk, says};
use super::*;
use crate::filing::Ask;
use crate::worker::HOME;

const CTRL: egui::Modifiers = egui::Modifiers::COMMAND;
const SHIFT: egui::Modifiers = egui::Modifiers::SHIFT;

fn picked(desk: &Desk) -> Vec<i64> {
    desk.it.shell.picked().iter().map(|it| it.id).collect()
}

/// Le geste demandé : ses messages, et où ils vont.
fn asked(desk: &Desk) -> (Vec<i64>, Target) {
    match moves(&desk.it).remove(0) {
        Ask::File { params, .. } => (params.items.iter().map(|it| it.id).collect(), params.to),
        other => panic!("{other:?}"),
    }
}

/// Une réception de cinq messages, 3 et 5 choisis.
fn chosen() -> Desk {
    let mut desk = Desk::of(played(), 1_280.0);
    desk.it.shell.close_message();
    desk.click_with("Sujet 3", CTRL);
    desk.click_with("Sujet 5", CTRL);
    desk.it.take();
    desk
}

#[test]
fn control_adds_and_removes_shift_takes_the_range_and_a_plain_click_goes_on() {
    let mut desk = Desk::of(played(), 1_280.0);
    // Le message ouvert en fait partie : on ajoute à ce qu'on regarde.
    let texts = desk.click_with("Sujet 4", CTRL);
    assert_eq!(picked(&desk), [2, 4]);
    assert!(says(&texts, "2 messages choisis"), "{texts:?}");
    desk.click_with("Sujet 4", CTRL);
    assert_eq!(picked(&desk), [2]);
    desk.click_with("Sujet 5", SHIFT);
    assert_eq!(picked(&desk), [2, 4, 5], "de l'ancre au clic");
    desk.click("Sujet 1");
    assert_eq!(picked(&desk), [1, 2, 4, 5]);
    // Le contrôle : rien ne s'est ouvert, rien n'est lu.
    let asked = desk.it.take();
    let opens = |it: &crate::worker::Request| matches!(it, crate::worker::Request::Open { .. });
    assert!(!asked.iter().any(opens), "{asked:?}");
    // « Terminé » rend le message, et un clic l'ouvre de nouveau.
    desk.click("Terminé");
    assert!(!desk.it.shell.is_picking() && desk.it.shell.selected == Some(2));
    desk.click("Sujet 1");
    assert_eq!(desk.it.shell.selected, Some(1));
}

#[test]
fn the_keyboard_picks_too_and_nothing_else_answers() {
    let mut desk = Desk::of(played(), 1_280.0);
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    assert_eq!(picked(&desk), [2, 3, 4]);
    desk.it.take();
    for key in [egui::Key::R, egui::Key::U, egui::Key::J, egui::Key::Enter] {
        desk.press(key);
    }
    assert!(desk.it.take().is_empty() && desk.it.shell.compose.is_none());
    assert_eq!(picked(&desk), [2, 3, 4]);
    desk.press(egui::Key::Escape);
    assert!(!desk.it.shell.is_picking() && desk.it.shell.selected == Some(2));
    // Par le menu ou sa touche : le mode tient, même vide.
    desk.press(PICK_KEY);
    desk.click("Sujet 2");
    assert!(desk.it.shell.is_picking() && picked(&desk).is_empty());
    desk.press(egui::Key::E);
    assert!(moves(&desk.it).is_empty());
}

#[test]
fn a_lot_leaves_together_and_comes_back_together() {
    for (key, role) in [
        (egui::Key::E, Role::Archive),
        (egui::Key::Delete, Role::Trash),
    ] {
        let mut desk = chosen();
        let before = desk.it.shell.folders[0].total;
        desk.press(key);
        assert_eq!(asked(&desk), (vec![3, 5], Target::Role(role)));
        assert_eq!(ids(&desk.it), [1, 2, 4]);
        assert_eq!(desk.it.shell.folders[0].total, before - 2);
        assert!(!desk.it.shell.is_picking() && desk.it.shell.selected.is_none());
        let receipts = vec![receipt(3), receipt(5)];
        let answer = mailapi::filing::Filed {
            receipt: receipts.clone(),
            ..nothing()
        };
        desk.it.say(filed(1, answer));
        assert!(
            said(&desk.it).ends_with(" : 2 messages"),
            "{}",
            said(&desk.it)
        );
        assert!(matches!(
            desk.it.shell.offer,
            Some(Offer::Undo { gesture: 1, .. })
        ));
        desk.it.take();
        desk.it.shell.undo_last();
        let sent = moves(&desk.it);
        assert!(
            matches!(&sent[..], [Ask::Undo { receipt, .. }] if *receipt == receipts),
            "{sent:?}"
        );
        let answer = Undone {
            restored: vec![place(3), place(5)],
            ..nothing_undone()
        };
        desk.it.say(undone(1, answer));
        assert_eq!(ids(&desk.it), [1, 2, 3, 4, 5]);
        assert_eq!(desk.it.shell.folders[0].total, before);
        assert_eq!(said(&desk.it), "C'est remis comme avant");
        assert!(desk.it.shell.selected.is_none(), "rien ne s'ouvre");
    }
}

#[test]
fn only_what_the_receipt_names_stays_out_and_is_undone() {
    let mut desk = chosen();
    desk.press(egui::Key::E);
    desk.it.take();
    let answer = mailapi::filing::Filed {
        receipt: vec![receipt(3)],
        refused: vec![Refusal {
            message: 5,
            folder: None,
            code: "x".to_owned(),
            reason: "Le fournisseur n'en veut pas.".to_owned(),
        }],
        ..nothing()
    };
    desk.it.say(filed(1, answer));
    assert_eq!(ids(&desk.it), [1, 2, 4, 5]);
    let text = said(&desk.it);
    assert!(
        text.contains("Sujet 3") && text.contains("1 n'a pas bougé : Le fournisseur"),
        "{text}"
    );
    // Le reste est encore choisi : un geste le range ailleurs.
    assert_eq!(picked(&desk), [5]);
    desk.it.shell.undo_last();
    let restored = Undone {
        restored: vec![place(3)],
        ..nothing_undone()
    };
    desk.it.say(undone(1, restored));
    assert_eq!(ids(&desk.it), [1, 2, 3, 4, 5]);
}

#[test]
fn half_an_undo_says_how_many_came_back() {
    let mut desk = chosen();
    desk.press(egui::Key::E);
    let answer = mailapi::filing::Filed {
        receipt: vec![receipt(3), receipt(5)],
        ..nothing()
    };
    desk.it.say(filed(1, answer));
    desk.it.shell.undo_last();
    // L'un revient, l'autre attend ; puis un geste plus récent l'a emporté.
    let first = Undone {
        restored: vec![place(3)],
        busy: vec![place(5)],
        ..nothing_undone()
    };
    desk.it.say(undone(1, first));
    assert_eq!(ids(&desk.it), [1, 2, 3, 4]);
    desk.it.take();
    age_the_undo(&mut desk.it.shell);
    desk.it.shell.ask_undo();
    let sent = moves(&desk.it);
    assert!(
        matches!(&sent[..], [Ask::Undo { receipt: left, .. }] if *left == [receipt(5)]),
        "{sent:?}"
    );
    let last = Undone {
        superseded: vec![place(5)],
        ..nothing_undone()
    };
    desk.it.say(undone(1, last));
    let text = said(&desk.it);
    assert!(text.starts_with("1 message remis sur 2"), "{text}");
    assert_eq!(ids(&desk.it), [1, 2, 3, 4], "5 n'est pas revenu");
}

#[test]
fn a_cut_gives_every_line_back_and_sends_nothing_again() {
    let mut desk = chosen();
    desk.press(egui::Key::E);
    let ask = moves(&desk.it).remove(0);
    desk.it.say(failed(ask, true, false));
    assert_eq!(ids(&desk.it), [1, 2, 3, 4, 5]);
    assert!(said(&desk.it).contains("on ne sait pas si 2 messages"));
    assert!(moves(&desk.it).is_empty());
}

#[test]
fn the_folder_is_chosen_for_all_of_them_when_they_share_an_account() {
    let mut desk = chosen();
    desk.press(super::super::moving::MOVE_KEY);
    let texts = desk.click("Factures");
    assert!(!says(&texts, "Chercher un dossier"));
    assert_eq!(asked(&desk), (vec![3, 5], Target::Folder(8)));

    // De deux comptes : la raison, et pas de liste.
    let mut desk = Desk::of(played(), 1_280.0);
    let shell = &mut desk.it.shell;
    shell.close_message();
    shell.current = Some(HOME);
    for (row, folder) in shell.rows.iter_mut().zip([4, 14, 4, 4, 4]) {
        row.folder = Some(folder);
    }
    desk.click_with("Sujet 1", CTRL);
    desk.click_with("Sujet 2", CTRL);
    desk.it.take();
    desk.press(super::super::moving::MOVE_KEY);
    assert!(said(&desk.it).contains("plusieurs comptes"));
    assert!(!desk.it.shell.moving.is_choosing());
    // Le contrôle : archiver, lui, vaut pour tous les comptes à la fois.
    desk.press(egui::Key::E);
    let ask = moves(&desk.it).remove(0);
    assert!(matches!(&ask, Ask::File { params, .. }
            if params.items.iter().all(|it| it.from == Origin::Inboxes) && params.items.len() == 2));
}

#[test]
fn an_account_without_an_archive_keeps_them_chosen_and_asks_where() {
    let mut desk = chosen();
    desk.press(egui::Key::E);
    desk.it.take();
    let answer = mailapi::filing::Filed {
        undecided: vec![Undecided {
            account: 1,
            role: Role::Archive,
            candidates: Vec::new(),
            messages: vec![3, 5],
            reason: "Pas de dossier d'archive.".to_owned(),
        }],
        ..nothing()
    };
    desk.it.say(filed(1, answer));
    assert_eq!(picked(&desk), [3, 5]);
    desk.click("Créer « Archive »");
    let path = "Archive".to_owned();
    assert_eq!(
        asked(&desk),
        (vec![3, 5], Target::Create { account: 1, path })
    );
}

#[test]
fn a_choice_does_not_outlive_its_list() {
    let mut desk = chosen();
    // Une ligne partie ailleurs n'est plus visée ; les autres restent choisies.
    desk.it.shell.rows.retain(|it| it.id != 3);
    assert_eq!(picked(&desk), [5]);
    let rows: Vec<dto::Row> = (1..=5).map(row).collect();
    desk.it.shell.open_folder(7);
    desk.play_still();
    desk.it.shell.open_folder(4);
    desk.it.shell.rows = rows;
    desk.play_still();
    assert!(!desk.it.shell.is_picking() && picked(&desk).is_empty());
}

#[test]
fn choosing_keeps_what_was_being_written() {
    let mut desk = Desk::of(played(), 1_280.0);
    desk.it.shell.compose = Some(super::super::answers::written("en cours", None, 5));
    desk.click_with("Sujet 4", CTRL);
    assert!(desk.it.shell.is_picking() && desk.it.shell.compose.is_none());
    assert_eq!(desk.it.saved(), ["en cours"]);
    // Et écrire finit le choix.
    desk.it
        .shell
        .put_on_screen(super::super::answers::written("suite", None, 6));
    assert!(!desk.it.shell.is_picking());
}

/// Rangé à moitié faute d'archive dans l'autre compte : le reste attend, choisi, avec la question.
/// Sauf si l'on lit déjà autre chose.
#[test]
fn what_a_half_filed_lot_leaves_waits_with_its_question() {
    let answer = || mailapi::filing::Filed {
        receipt: vec![receipt(3)],
        undecided: vec![Undecided {
            account: 1,
            role: Role::Archive,
            candidates: Vec::new(),
            messages: vec![5],
            reason: "Pas de dossier d'archive.".to_owned(),
        }],
        ..nothing()
    };
    let mut desk = chosen();
    desk.press(egui::Key::E);
    desk.it.take();
    desk.it.say(filed(1, answer()));
    assert_eq!(picked(&desk), [5]);
    assert!(
        desk.it.shell.offer.is_some(),
        "ce qui est parti s'annule encore"
    );
    desk.click("Créer « Archive »");
    assert_eq!(asked(&desk).0, [5]);

    let mut desk = chosen();
    desk.press(egui::Key::E);
    desk.it.shell.open_message(1, false);
    desk.it.say(filed(1, answer()));
    assert!(!desk.it.shell.is_picking());
    assert_eq!(desk.it.shell.selected, Some(1));
}

/// Maj+flèche ne choisit que dans la liste : ailleurs, elle rangerait ce qu'on écrit.
#[test]
fn shift_and_an_arrow_only_pick_in_the_list() {
    let mut desk = Desk::of(played(), 1_280.0);
    desk.it.shell.compose = Some(super::super::answers::written("en cours", None, 5));
    desk.play_still();
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    assert!(!desk.it.shell.is_picking() && desk.it.shell.compose.is_some());
    // Hors du texte aussi.
    desk.ctx.memory_mut(|it| it.stop_text_input());
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    assert!(!desk.it.shell.is_picking() && desk.it.shell.compose.is_some());

    let mut desk = Desk::of(played(), 1_280.0);
    desk.it.shell.show_page(super::super::pages::Tab::General);
    desk.play_still();
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    assert!(!desk.it.shell.is_picking(), "sous les paramètres");

    let mut desk = Desk::of(played(), 1_280.0);
    desk.play_still();
    desk.press(super::super::moving::MOVE_KEY);
    desk.press_with(egui::Key::ArrowDown, SHIFT);
    assert!(!desk.it.shell.is_picking(), "sous la liste des dossiers");
}

/// Ce qu'on ouvre pour écrire se voit : il prend la place de ce qu'on choisissait.
#[test]
fn writing_ends_the_choice_and_shows_the_letter() {
    let mut desk = chosen();
    desk.it
        .shell
        .open_compose(super::super::answers::written("bonjour", None, 7));
    let texts = desk.play_still();
    assert!(
        says(&texts, "Envoyer") && !says(&texts, "2 messages choisis"),
        "{texts:?}"
    );
    assert!(!desk.it.shell.is_picking());
}

#[test]
fn a_lot_too_big_for_the_service_is_said_before_asking() {
    let limit = mailcore::store::filing::FILE_LIMIT;
    let mut desk = Desk::of(played(), 1_280.0);
    desk.it.shell.close_message();
    desk.it.shell.rows = (1..=i64::try_from(limit).unwrap() + 1).map(row).collect();
    desk.play_still();
    let last = i64::try_from(limit).unwrap() + 1;
    desk.it.shell.pick(1);
    desk.it.shell.pick_to(last);
    desk.it.take();
    desk.press(egui::Key::E);
    assert!(moves(&desk.it).is_empty() && desk.it.shell.is_picking());
    assert!(
        said(&desk.it).contains("au plus à la fois"),
        "{}",
        said(&desk.it)
    );
    // Un de moins, et tout part.
    desk.it.shell.pick(last);
    desk.press(egui::Key::E);
    assert_eq!(asked(&desk).0.len(), limit);
}

/// En petite fenêtre, la liste reste : c'est elle qu'on clique.
#[test]
fn a_small_window_keeps_the_list_while_choosing() {
    let mut desk = Desk::of(played(), 700.0);
    desk.it.shell.close_message();
    desk.play_still();
    let texts = desk.click_with("Sujet 3", CTRL);
    for label in ["Sujet 1", "Archiver", "Corbeille", "Déplacer", "Terminé"] {
        assert!(says(&texts, label), "{label} : {texts:?}");
    }
    let texts = desk.click("Sujet 4");
    assert_eq!(picked(&desk), [3, 4]);
    assert!(says(&texts, "2 choisis"), "{texts:?}");
    desk.click("Archiver");
    assert_eq!(asked(&desk).0, [3, 4]);
}

/// Le reçu d'un autre message ne compte pas pour ceux-ci, et ne s'annule pas avec eux.
#[test]
fn a_foreign_receipt_changes_nothing() {
    let mut desk = chosen();
    desk.press(egui::Key::E);
    let foreign = Receipt {
        message: 99,
        folder: 4,
        to: FiledTo::Folder(5),
        copies: 1,
    };
    let answer = mailapi::filing::Filed {
        receipt: vec![foreign],
        ..nothing()
    };
    desk.it.say(filed(1, answer));
    assert_eq!(ids(&desk.it), [1, 2, 3, 4, 5]);
    assert!(desk.it.shell.offer.is_none());

    let mut desk = chosen();
    desk.press(egui::Key::E);
    desk.it.take();
    let answer = mailapi::filing::Filed {
        receipt: vec![receipt(99), receipt(3), receipt(5)],
        ..nothing()
    };
    desk.it.say(filed(1, answer));
    desk.it.shell.undo_last();
    let sent = moves(&desk.it);
    assert!(
        matches!(&sent[..], [Ask::Undo { receipt: it, .. }] if *it == [receipt(3), receipt(5)]),
        "{sent:?}"
    );
}
