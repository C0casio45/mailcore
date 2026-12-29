//! Ce que l'écran affirme est vrai, et ce qu'il demande est faisable d'ici.

#![allow(clippy::unwrap_used)]

use super::answers::{Played, Real, written};
use super::panes::tests::hello;
use super::tests::reading;
use super::*;
use crate::settle::tests::{Screen, click_through, settled};

fn line(state: &str) -> dto::Outgoing {
    serde_json::from_value(serde_json::json!({
        "id": 3, "account": 1, "sender": "", "recipients": ["b@exemple.invalid"],
        "state": state, "doubtful": state == "committing", "attempts": 1, "queued_at": 0,
        "last_error": null, "resendable": false,
    }))
    .unwrap()
}

/// Ce qu'un écran montre, une ligne par texte.
fn shown(mut draw: impl FnMut(&mut egui::Ui)) -> String {
    let texts = settled(&mut Screen::new(), &mut draw);
    let texts: Vec<String> = texts.into_iter().map(|it| it.0).collect();
    texts.join("\n")
}

/// Un message de la file, refusé par le serveur, l'écran ouvert dessus.
fn refused() -> (Real, i64) {
    let mut it = Real::new();
    it.send_a_stored_draft("à corriger");
    it.serve_the_send();
    it.serve_the_rest();
    let id = it.it.shell.outbox[0].id;
    let failed = mailcore::SendState::Failed;
    it.store
        .commit_outgoing(mailcore::OutboxId(id), failed)
        .unwrap();
    it.it.shell.compose = None;
    it.it.shell.worker.ask(Request::Outbox);
    it.serve_the_rest();
    assert_eq!(it.it.shell.outbox[0].state, "failed");
    (it, id)
}

fn choose(it: &mut Real, path: &[&str]) {
    let shell = &mut it.it.shell;
    click_through(&mut Screen::new(), path, |ui| shell.outbox_view(ui));
    it.serve_the_rest();
}

/// Le défaut : « Vérifiez l'adresse, puis renvoyez le message », sans aucun bouton pour le faire.
#[test]
fn a_refused_message_is_corrected_from_the_screen() {
    let (mut it, _) = refused();
    choose(&mut it, &["Corriger"]);
    let compose = it.it.shell.compose.clone().unwrap();
    assert_eq!(compose.text, "à corriger");
    assert_eq!(compose.to, "b@exemple.fr");
    assert_eq!(it.said(), "Le message est rouvert.");
    assert!(it.it.shell.outbox.is_empty() && it.store.outbox().unwrap().is_empty());
    assert_eq!(it.bodies().len(), 1);
    assert_eq!(compose.draft, Some(it.bodies()[0].0));
}

#[test]
fn a_refused_message_is_thrown_away_once_confirmed() {
    let (mut it, _) = refused();
    choose(&mut it, &["Jeter"]);
    assert_eq!(it.store.outbox().unwrap().len(), 1, "sans confirmation");
    choose(&mut it, &["Jeter le message"]);
    assert_eq!(it.said(), "Message jeté.");
    assert!(it.store.outbox().unwrap().is_empty());
    assert!(it.bodies().is_empty());
}

/// Une rédaction est ouverte : elle reste, et le message attend dans les brouillons. Et renvoyé d'un
/// autre poste entre-temps, il ne revient pas : il part.
#[test]
fn a_correction_replaces_nothing_and_takes_nothing_back() {
    let (mut it, _) = refused();
    it.it.shell.compose = Some(written("autre", None, 50));
    choose(&mut it, &["Corriger"]);
    assert_eq!(it.it.shell.compose.as_ref().unwrap().text, "autre");
    assert_eq!(it.said(), "Le message est dans les brouillons.");
    assert_eq!(it.bodies().len(), 1);

    let (mut it, id) = refused();
    let queued = mailcore::SendState::Queued;
    it.store
        .commit_outgoing(mailcore::OutboxId(id), queued)
        .unwrap();
    choose(&mut it, &["Corriger"]);
    assert!(it.it.shell.compose.is_none() && it.bodies().is_empty());
    assert!(it.said().contains("déjà été renvoyé"), "{}", it.said());
    assert_eq!(it.store.outbox().unwrap().len(), 1);
}

#[test]
fn only_a_refused_line_offers_to_correct_or_to_throw_away() {
    for (state, offered) in [
        ("queued", false),
        ("sending", false),
        ("committing", false),
        ("sent", false),
        (dto::PREPARING, false),
        ("failed", true),
    ] {
        let mut shell = reading();
        shell.outbox = vec![line(state)];
        let said = shown(|ui| shell.outbox_view(ui));
        for gesture in ["Corriger", "Jeter"] {
            assert_eq!(said.lines().any(|it| it == gesture), offered, "{state}");
        }
    }
}

/// Une panne de la recherche n'est pas une absence.
#[test]
fn a_search_that_did_not_run_does_not_say_that_nothing_matches() {
    let answer = |available: bool| {
        let results = dto::Results {
            rows: Vec::new(),
            count: 0,
            truncated: false,
            search_available: available,
            semantic: None,
        };
        let mut it = Played::new();
        it.shell.current = Some(4);
        it.shell.searching = Some("facture".to_owned());
        it.say(Reply::Search {
            query: "facture".to_owned(),
            newest: false,
            results: Box::new(results),
        });
        shown(|ui| it.shell.list_pane(ui))
    };
    let broken = answer(false);
    assert!(!broken.contains("Rien ne contient"), "{broken}");
    assert!(broken.contains("La recherche ne marche pas pour l'instant."));
    assert!(broken.contains("« Reconstruire l'index »"), "{broken}");
    // Le contrôle : elle a cherché, et n'a rien trouvé.
    assert!(answer(true).contains("Rien ne contient « facture »."));
}

/// Pas de compte, des comptes en pause, pas de serveur d'envoi : trois problèmes, trois gestes.
#[test]
fn what_prevents_writing_is_the_real_reason() {
    let said = |accounts: &[(bool, bool)], far: bool| {
        let mut it = Played::new();
        let model = it.shell.accounts[0].clone();
        let accounts = accounts
            .iter()
            .map(|&(can_send, enabled)| dto::Account {
                can_send,
                enabled,
                ..model.clone()
            })
            .collect();
        it.say(Reply::Accounts(accounts));
        if far {
            it.shell.worker = Worker::far();
        }
        it.shell.start_compose();
        assert!(it.shell.compose.is_none());
        it.shell.status.unwrap().1
    };
    let none = said(&[], false);
    assert!(none.contains("ajoutez d'abord un compte"), "{none}");
    let paused = said(&[(true, false), (false, false)], false);
    assert!(
        paused.contains("en pause") && paused.contains("« Reconnecter… »"),
        "{paused}"
    );
    let server = said(&[(false, true)], false);
    assert!(server.contains("« Serveur d'envoi… »"), "{server}");
    // Celui qui saurait envoyer est en pause ; l'autre n'a pas de serveur : c'est le premier qu'on
    // remet en marche.
    let mixed = said(&[(true, false), (false, true)], false);
    assert!(mixed.contains("« Reconnecter… »"), "{mixed}");
    for accounts in [&[][..], &[(true, false)], &[(false, true)]] {
        let far = said(accounts, true);
        assert!(!far.contains("Paramètres"), "{far}");
        assert!(far.contains("sur l'ordinateur qui relève le courrier"));
    }
}

#[test]
fn the_outbox_counts_what_did_not_leave_apart_from_what_nobody_knows() {
    let header = |states: &[&str]| {
        let mut shell = reading();
        shell.outbox = states.iter().map(|it| line(it)).collect();
        for (n, line) in shell.outbox.iter_mut().enumerate() {
            line.id = 10 + i64::try_from(n).unwrap();
        }
        shown(|ui| shell.outbox_view(ui))
    };
    let said = header(&["failed", "sent"]);
    assert!(said.contains("1 message pas encore parti"), "{said}");
    assert!(!said.contains("en cours"), "{said}");
    assert!(header(&["failed", "queued"]).contains("2 messages pas encore partis"));
    let said = header(&["committing", "queued"]);
    assert!(
        said.contains("1 message pas encore parti, 1 à vérifier"),
        "{said}"
    );
    let said = header(&["committing"]);
    assert!(said.contains("1 à vérifier") && !said.contains("pas encore parti"));
}

/// Relu en partie : rien ne manque qu'on sache nommer, donc rien « sans » quoi continuer.
#[test]
fn a_message_read_in_part_is_checked_and_a_lost_piece_is_left_out() {
    for (missing, button) in [
        (vec![dto::PARTLY_READ], "J'ai vérifié"),
        (vec!["devis.pdf"], "Continuer sans"),
        // Une pièce manque aussi : c'est elle qu'on accepte de laisser.
        (vec!["devis.pdf", dto::PARTLY_READ], "Continuer sans"),
    ] {
        let mut shell = reading();
        let mut compose = written("texte", None, 1);
        compose.missing = missing.iter().map(|it| (*it).to_owned()).collect();
        shell.compose = Some(compose);
        let said = shown(|ui| shell.compose_zone(ui));
        for it in ["J'ai vérifié", "Continuer sans"] {
            let there = said.lines().any(|line| line == it);
            assert_eq!(there, it == button, "{missing:?} : {said}");
        }
        assert!(said.contains(&format!("« {button} »")), "{said}");
        click_through(&mut Screen::new(), &[button], |ui| shell.compose_zone(ui));
        assert!(shell.compose.unwrap().missing.is_empty());
    }
}

#[test]
fn two_versions_that_do_not_agree_are_said_without_jargon() {
    let mut it = Played::new();
    it.say(Reply::Hello(dto::Hello {
        protocol: mailapi::PROTOCOL + 1,
        ..hello()
    }));
    let message = it.shell.fatal.clone().unwrap();
    let said = shown(|ui| fatal(ui, &message));
    assert!(said.contains("Mise à jour nécessaire"), "{said}");
    for word in ["coquille", "protocole", "Incompatible"] {
        assert!(!said.contains(word), "{word} : {said}");
    }
}

/// L'annulation peut arriver après un refus : « en cours de remise » serait faux.
#[test]
fn a_cancel_that_comes_too_late_points_to_the_outbox() {
    let mut it = Played::new();
    it.say(Reply::Cancelled {
        id: 3,
        cancelled: false,
        draft: None,
        missing: Vec::new(),
    });
    let said = it.shell.status.unwrap().1;
    assert!(said.starts_with("Trop tard"), "{said}");
    assert!(said.contains("« Boîte d'envoi »"), "{said}");
    assert!(!said.contains("remise"), "{said}");
}

/// Les comptes se chargent : « aucun compte » serait faux.
#[test]
fn filters_wait_for_the_accounts_before_saying_there_is_none() {
    let mut it = Played::new();
    it.shell.accounts.clear();
    it.shell.open_filters();
    let said = shown(|ui| it.shell.filters_page(ui));
    assert!(said.contains("Chargement…"), "{said}");
    assert!(!said.contains("Aucun compte"), "{said}");
    // Le contrôle : le service a répondu qu'il n'y en a pas.
    it.say(Reply::Accounts(Vec::new()));
    let said = shown(|ui| it.shell.filters_page(ui));
    assert!(said.contains("Aucun compte"), "{said}");
}

/// Ce que le bouton « Envoyer » promet dépend de qui remet : ici, il faut rester ouvert.
#[test]
fn the_send_button_says_when_the_message_leaves() {
    let mut it = Played::new();
    let queued = || {
        Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: vec!["b@exemple.invalid".to_owned()],
            hold: 10,
        }))
    };
    it.say(queued());
    let said = it.shell.status.clone().unwrap().1;
    assert!(
        said.contains("Laissez mailcore ouvert jusque-là."),
        "{said}"
    );
    it.shell.worker = Worker::far();
    it.shell.is_leaving(3, 10, "Message en file.".to_owned());
    let said = it.shell.status.clone().unwrap().1;
    assert!(said.contains("même si vous fermez mailcore"), "{said}");
}

/// Une relève faite en fond n'annonce rien au client : sans question, un mot de passe refusé restait
/// invisible tant qu'aucune page ne demandait les tâches.
#[test]
fn an_idle_window_still_asks_how_the_mail_goes_but_rarely() {
    let mut it = Played::new();
    let ctx = egui::Context::default();
    let asked = |it: &Played| {
        let asked = it.take();
        asked
            .iter()
            .filter(|it| matches!(it, Request::Jobs))
            .count()
    };
    it.shell.jobs.clear();
    it.shell.background = None;
    it.shell.poll_jobs(&ctx);
    asked(&it);
    it.shell.poll_jobs(&ctx);
    assert_eq!(asked(&it), 0, "au repos, à chaque image");
    it.shell.jobs_waited = false;
    it.shell.jobs_polled = Instant::now().checked_sub(JOBS_IDLE);
    it.shell.poll_jobs(&ctx);
    assert_eq!(asked(&it), 1);
    it.shell.poll_jobs(&ctx);
    assert_eq!(asked(&it), 0, "la réponse est attendue");
}
