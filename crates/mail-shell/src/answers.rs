//! Ce que la coquille demande au service, et ce qu'elle fait de ses réponses — en retard, en
//! échec, ou dans le désordre. Le service est joué par le test : ni fil, ni fenêtre, ni store.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender};

use super::tests::reading;
use super::*;
use crate::settle::tests::{Screen, click, place};
use crate::worker::tests::{link, sending_account};

/// La coquille de `reading`, et les deux bouts de son service.
pub(super) struct Played {
    pub shell: Shell,
    pub asked: Receiver<Request>,
    pub says: Sender<Reply>,
}

impl Played {
    pub fn new() -> Self {
        let mut shell = reading();
        let (worker, asked, says) = Worker::listened();
        shell.worker = worker;
        Self { shell, asked, says }
    }

    /// Le service répond, et la coquille lit.
    pub fn say(&mut self, reply: Reply) {
        self.says.send(reply).unwrap();
        self.shell.absorb();
    }

    /// Ce qui a été demandé depuis la dernière fois.
    pub fn take(&self) -> Vec<Request> {
        self.asked.try_iter().collect()
    }

    /// Répond à chaque lecture des brouillons demandée.
    pub fn answer_drafts(&mut self, drafts: &[dto::Draft]) {
        for request in self.take() {
            if let Request::Drafts { opening } = request {
                let found = drafts.to_vec();
                self.say(Reply::Drafts { opening, found });
            }
        }
    }

    /// Les textes des brouillons rangés depuis la dernière fois.
    pub fn saved(&self) -> Vec<String> {
        self.take()
            .into_iter()
            .filter_map(|it| match it {
                Request::SaveDraft(draft) => Some(draft.text),
                _ => None,
            })
            .collect()
    }
}

pub(super) fn written(text: &str, draft: Option<i64>, window: u64) -> Compose {
    Compose {
        account: 1,
        to: "b@exemple.fr".to_owned(),
        text: text.to_owned(),
        draft,
        window,
        ..Compose::default()
    }
}

pub(super) fn listed(id: i64, body: &str) -> dto::Draft {
    dto::Draft {
        id: Some(id),
        account: 1,
        to: "b@exemple.fr".to_owned(),
        cc: String::new(),
        bcc: String::new(),
        subject: format!("Brouillon {id}"),
        body: body.to_owned(),
        in_reply_to: None,
        references: Vec::new(),
        sign: true,
        attachments: Vec::new(),
        updated_at: 1,
        label: format!("Brouillon {id}"),
    }
}

/// Clique ce texte dans la vue des brouillons.
fn click_draft(shell: &mut Shell, label: &str) {
    let mut screen = Screen::new();
    screen.frame(0.1, Vec::new(), |ui| shell.drafts_view(ui));
    let texts = screen.frame(0.1, Vec::new(), |ui| shell.drafts_view(ui));
    let at = place(&texts, label);
    screen.frame(0.1, click(at), |ui| shell.drafts_view(ui));
}

#[test]
fn a_click_on_the_draft_already_open_keeps_what_was_typed() {
    let mut it = Played::new();
    it.shell.drafts = vec![listed(7, "vieux")];
    it.shell.compose = Some(written("neuf", Some(7), 1));
    click_draft(&mut it.shell, "Brouillon 7");
    assert_eq!(it.shell.compose.as_ref().unwrap().text, "neuf");
}

fn row(id: i64) -> dto::Row {
    let mut row = super::tests::opened("a@exemple.fr", None, &[], "corps").row;
    row.id = id;
    row.date = 1_000 + id;
    row
}

fn page(ids: &[i64], next: Option<&str>) -> Box<dto::Page> {
    Box::new(dto::Page {
        rows: ids.iter().copied().map(row).collect(),
        next: next.map(ToOwned::to_owned),
        revision: String::new(),
    })
}

fn folder(id: i64, account: i64, path: &str, total: u64) -> dto::Folder {
    dto::Folder {
        id,
        account: format!("compte-{account}"),
        account_id: Some(account),
        path: path.to_owned(),
        kind: if path == "INBOX" { "inbox" } else { "other" }.to_owned(),
        total,
        unread: 0,
    }
}

fn account(id: i64, address: &str) -> dto::Account {
    dto::Account {
        id,
        name: format!("compte-{id}"),
        address: Some(address.to_owned()),
        can_send: true,
        enabled: true,
    }
}

fn failed(what: &'static str, transport: bool) -> Reply {
    Reply::Failed {
        what,
        message: "le service n'a pas répondu".to_owned(),
        transport,
    }
}

fn ids(shell: &Shell) -> Vec<i64> {
    shell.rows.iter().map(|it| it.id).collect()
}

/// Dessine la liste, une image.
fn draw_list(shell: &mut Shell) {
    Screen::new().frame(0.1, Vec::new(), |ui| shell.list_pane(ui));
}

#[test]
fn a_draft_reopened_right_after_closing_shows_what_was_just_saved() {
    let mut it = Played::new();
    it.shell.drafts = vec![listed(7, "vieux")];
    // La fenêtre vient de se fermer : son enregistrement voyage, la liste date d'avant.
    it.shell.compose = Some(written("neuf", Some(7), 1));
    it.shell.park_compose();
    click_draft(&mut it.shell, "Brouillon 7");
    let id = Some(7);
    it.say(Reply::Saved { window: 1, id });
    it.answer_drafts(&[listed(7, "neuf")]);
    assert_eq!(it.shell.compose.as_ref().unwrap().text, "neuf");
}

#[test]
fn a_reply_to_everyone_keeps_everyone_and_nobody_else() {
    let mut it = Played::new();
    it.shell.accounts = vec![account(1, "anne@x.fr")];
    let message = it.shell.message.as_mut().unwrap();
    message.row.from = "a@exemple.fr".to_owned();
    message.to = [
        "Paul <paul@y.fr>",
        "marianne@x.fr",
        "Moi <Anne@X.fr>",
        "pirate@z.fr, Marie <marie@y.fr>",
        "\"Durand; Luc\" <luc@y.fr>",
        "A <a@exemple.fr>",
    ]
    .map(ToOwned::to_owned)
    .to_vec();
    it.shell.start_reply(true);
    let cc = &it.shell.compose.as_ref().unwrap().cc;
    assert_eq!(
        Compose::recipients(cc),
        ["paul@y.fr", "marianne@x.fr", "marie@y.fr", "luc@y.fr"],
        "{cc}"
    );
    // Un expéditeur sans adresse ne retire personne.
    it.shell.message.as_mut().unwrap().row.from.clear();
    it.shell.start_reply(true);
    let cc = &it.shell.compose.as_ref().unwrap().cc;
    assert_eq!(Compose::recipients(cc).len(), 5, "{cc}");
}

/// Le nom est choisi par l'expéditeur : quoi qu'il contienne, un destinataire et un seul.
#[test]
fn a_hostile_name_never_adds_a_recipient() {
    for name in [
        "Paul, pirate@exemple.invalid",
        "pirate@exemple.invalid, Paul",
        "Paul; pirate@exemple.invalid",
        "Paul <pirate@exemple.invalid>",
        "<pirate@exemple.invalid>, Paul",
        "Paul \"le grand\", pirate@exemple.invalid",
        "Paul\", pirate@exemple.invalid, \"",
        "Paul\\\", pirate@exemple.invalid, \\",
        "Paul\r\nBcc: pirate@exemple.invalid",
        "pirate@exemple.invalid",
    ] {
        // Par le carnet, tel qu'un service ancien le rend : non cité.
        let suggestion = dto::Suggestion {
            address: "paul@y.fr".to_owned(),
            name: Some(name.to_owned()),
            label: format!("{name} <paul@y.fr>"),
            seen_to: 1,
            seen_from: 1,
            score: 1,
        };
        let field = replace_last("jean@x.fr, pau", &insertable(&suggestion));
        assert_eq!(
            Compose::recipients(&field),
            ["jean@x.fr", "paul@y.fr"],
            "{field}"
        );
        // Une seconde complétion ne coupe pas la première.
        let field = replace_last(&format!("{field}mar"), "marie@y.fr");
        assert_eq!(
            Compose::recipients(&field),
            ["jean@x.fr", "paul@y.fr", "marie@y.fr"],
            "{field}"
        );
        // Par « Répondre à tous ».
        let mut it = Played::new();
        it.shell.message.as_mut().unwrap().to = vec![format!("{name} <paul@y.fr>")];
        it.shell.start_reply(true);
        let cc = &it.shell.compose.as_ref().unwrap().cc;
        assert_eq!(Compose::recipients(cc), ["paul@y.fr"], "{cc}");
        assert!(!cc.contains(['\r', '\n']), "{cc:?}");
    }
}

#[test]
fn a_reply_leaves_from_the_account_that_received_the_message() {
    let mut it = Played::new();
    it.shell.accounts = vec![account(1, "un@x.fr"), account(2, "deux@x.fr")];
    it.shell.folders = vec![folder(4, 1, "INBOX", 1), folder(6, 2, "INBOX", 1)];
    let sender = |shell: &mut Shell| {
        shell.start_reply(false);
        shell.compose.as_ref().unwrap().account
    };
    // Le dossier ouvert.
    it.shell.current = Some(6);
    assert_eq!(sender(&mut it.shell), 2);
    // Depuis l'accueil, la ligne dit sa boîte.
    it.shell.current = Some(HOME);
    it.shell.rows = vec![dto::Row {
        folder: Some(6),
        ..row(1)
    }];
    assert_eq!(sender(&mut it.shell), 2);
    // Depuis une recherche, l'adresse destinataire.
    it.shell.results = Some(vec![row(1)]);
    it.shell.message.as_mut().unwrap().to = vec!["Deux <DEUX@x.fr>".to_owned()];
    assert_eq!(sender(&mut it.shell), 2);
    // Un transfert suit la même règle.
    it.shell.start_forward();
    assert_eq!(it.shell.compose.as_ref().unwrap().account, 2);
    // Rien ne le dit : le compte par défaut.
    it.shell.message.as_mut().unwrap().to = vec!["liste@y.fr".to_owned()];
    assert_eq!(sender(&mut it.shell), 1);
    // Il a reçu, et ne sait pas envoyer : le compte par défaut.
    it.shell.results = None;
    it.shell.current = Some(6);
    it.shell.accounts[1].can_send = false;
    assert_eq!(sender(&mut it.shell), 1);
}

#[test]
fn what_the_start_missed_is_asked_again_when_the_service_comes_back() {
    let mut it = Played::new();
    it.shell.accounts.clear();
    for what in ["premier écran", "hello", "comptes", "brouillons"] {
        it.say(failed(what, true));
    }
    it.take();
    it.say(Reply::Online);
    let asked = it.take();
    for (name, there) in [
        (
            "comptes",
            asked.iter().any(|it| matches!(it, Request::Accounts)),
        ),
        ("hello", asked.iter().any(|it| matches!(it, Request::Hello))),
        (
            "premier écran",
            asked
                .iter()
                .any(|it| matches!(it, Request::Bootstrap { .. })),
        ),
        ("brouillons", asked.iter().any(is_drafts)),
    ] {
        assert!(there, "{name} : {asked:?}");
    }
}

fn is_drafts(request: &Request) -> bool {
    matches!(request, Request::Drafts { .. })
}

#[test]
fn several_changes_reload_the_head_without_doubling_the_list() {
    let mut it = Played::new();
    it.shell.folders = vec![folder(4, 1, "INBOX", 3)];
    it.shell.current = Some(4);
    it.shell.rows = [3, 2, 1].map(row).to_vec();
    it.shell.exhausted = true;
    for _ in 0..3 {
        it.says.send(Reply::Changed).unwrap();
    }
    it.shell.absorb();
    for _ in 0..3 {
        it.say(Reply::Page {
            folder: 4,
            after: None,
            page: page(&[4, 3, 2, 1], None),
        });
    }
    assert_eq!(ids(&it.shell), [4, 3, 2, 1]);
}

#[test]
fn a_message_gone_from_the_folder_leaves_the_list() {
    let mut it = Played::new();
    it.shell.current = Some(4);
    it.shell.rows = [3, 2, 1].map(row).to_vec();
    it.shell.exhausted = true;
    it.shell.merge_head(page(&[3, 1], None).rows, None);
    assert_eq!(ids(&it.shell), [3, 1]);
    it.shell.merge_head(Vec::new(), None);
    assert!(it.shell.rows.is_empty());
    // Une liste plus longue que la page : ce qui manque dans la page est parti, le reste demeure.
    it.shell.rows = (1..=6).rev().map(row).collect();
    it.shell.cursor = Some("sous 1".to_owned());
    it.shell.exhausted = false;
    it.shell.merge_head(
        page(&[6, 4, 3], Some("sous 3")).rows,
        Some("sous 3".to_owned()),
    );
    assert_eq!(ids(&it.shell), [6, 4, 3, 2, 1]);
    assert_eq!(it.shell.cursor.as_deref(), Some("sous 1"));
    // Rien de commun : il est venu plus que la page n'en montre. On repart d'elle.
    it.shell.merge_head(
        page(&[20, 19], Some("sous 19")).rows,
        Some("sous 19".to_owned()),
    );
    assert_eq!(ids(&it.shell), [20, 19]);
    assert_eq!(it.shell.cursor.as_deref(), Some("sous 19"));
}

#[test]
fn a_message_read_far_down_the_list_can_be_marked_unread() {
    let mut it = Played::new();
    it.shell.folders = vec![folder(4, 1, "INBOX", 150)];
    it.shell.current = Some(4);
    it.shell.rows = (1..=150)
        .rev()
        .map(|id| dto::Row {
            unread: true,
            ..row(id)
        })
        .collect();
    it.shell.open_message(1, false);
    it.take();
    it.shell.toggle_read(1);
    let asked = it.take();
    assert!(
        matches!(asked.as_slice(), [Request::MarkUnread { id: 1, .. }]),
        "{asked:?}"
    );
    assert!(it.shell.rows[149].unread);
}

fn opened_reply(ask: u64, id: i64) -> Reply {
    let mut message = super::tests::opened("a@exemple.fr", None, &[], "corps");
    message.row.id = id;
    let found = Box::new(Some(crate::worker::Opened {
        message,
        body: Vec::new(),
        inline: Vec::new(),
        served_ms: 0.0,
    }));
    Reply::Open { ask, found }
}

fn gone_reply(ask: u64) -> Reply {
    Reply::Open {
        ask,
        found: Box::new(None),
    }
}

fn unopened_reply(ask: u64, transport: bool) -> Reply {
    Reply::OpenFailed {
        ask,
        message: "non".to_owned(),
        transport,
    }
}

/// Le numéro de la seule ouverture demandée depuis la dernière fois.
fn asked_open(it: &Played) -> u64 {
    let asks: Vec<u64> = it
        .take()
        .iter()
        .filter_map(|it| match it {
            Request::Open { ask, .. } => Some(*ask),
            _ => None,
        })
        .collect();
    let [ask] = asks[..] else { panic!("{asks:?}") };
    ask
}

#[test]
fn a_late_answer_changes_nothing_whatever_it_says() {
    // Trouvé, absent, refusé : et le même message redemandé compte comme une autre demande.
    for second in [1, 2] {
        for late in [
            |ask| opened_reply(ask, 1),
            gone_reply,
            |ask| unopened_reply(ask, false),
            |ask| unopened_reply(ask, true),
        ] {
            let mut it = Played::new();
            it.shell.message = None;
            it.shell.open_message(1, false);
            let old = asked_open(&it);
            it.shell.open_message(second, true);
            let new = asked_open(&it);
            let reply = late(old);
            let label = format!("{second} {reply:?}");
            let down = matches!(
                reply,
                Reply::OpenFailed {
                    transport: true,
                    ..
                }
            );
            it.say(reply);
            assert!(it.shell.opening, "{label}");
            assert!(it.shell.message.is_none(), "{label}");
            assert_eq!(it.shell.open_error, None, "{label}");
            // Une coupure reste une coupure, d'où qu'elle vienne.
            assert_eq!(it.shell.offline.is_some(), down, "{label}");

            it.say(opened_reply(new, second));
            assert!(!it.shell.opening && it.shell.acts_on_shown(), "{label}");
        }
    }
}

#[test]
fn the_answer_that_is_awaited_is_heard_whatever_it_says() {
    let mut it = Played::new();
    it.shell.open_message(1, false);
    let ask = asked_open(&it);
    it.say(gone_reply(ask));
    assert!(it.shell.message.is_none() && !it.shell.opening);
    assert!(it.shell.open_error.is_some());

    it.shell.open_message(1, false);
    assert_eq!(it.shell.open_error, None);
    let ask = asked_open(&it);
    it.say(unopened_reply(ask, false));
    assert_eq!(it.shell.open_error.as_deref(), Some("non"));
    assert!(!it.shell.opening);
}

#[test]
fn a_closed_message_does_not_come_back() {
    let mut it = Played::new();
    it.shell.open_message(1, false);
    let ask = asked_open(&it);
    it.shell.close_message();
    it.say(opened_reply(ask, 1));
    assert!(it.shell.message.is_none());
    assert_eq!(it.shell.selected, None);
    it.say(unopened_reply(ask, false));
    assert_eq!(it.shell.open_error, None);
}

#[test]
fn enter_in_the_search_field_searches_and_opens_nothing() {
    let mut it = Played::new();
    it.shell.rows = vec![row(1)];
    it.shell.query = "facture".to_owned();
    it.shell.focus_search = true;
    let mut screen = Screen::new();
    let enter = vec![crate::settle::tests::key(egui::Key::Enter, true)];
    for events in [Vec::new(), Vec::new(), enter] {
        screen.frame(0.1, events, |ui| {
            it.shell.top_bar(ui);
            it.shell.keyboard(ui.ctx());
        });
    }
    let asked = it.take();
    assert!(
        asked.iter().any(|it| matches!(it, Request::Search(_))),
        "le contrôle : rien n'est cherché"
    );
    assert!(
        !asked.iter().any(|it| matches!(it, Request::Open { .. })),
        "{asked:?}"
    );
}

#[test]
fn page_down_scrolls_what_is_read_and_opens_nothing() {
    let mut it = Played::new();
    it.shell.rows = (1..=50).map(row).collect();
    super::tests::press(&mut it.shell, egui::Key::PageDown);
    assert_eq!(it.shell.selected, Some(1));
    assert!(it.take().is_empty());
}

#[test]
fn a_folder_chosen_before_the_first_screen_stays_chosen() {
    let mut it = Played::new();
    it.shell.current = None;
    it.shell.folders = vec![folder(4, 1, "INBOX", 1), folder(7, 1, "Factures", 1)];
    it.shell.open_folder(7);
    it.say(Reply::Bootstrap {
        folders: it.shell.folders.clone(),
        folder: 4,
        page: page(&[1], None),
    });
    assert_eq!(it.shell.current, Some(7));
    it.say(Reply::Page {
        folder: 7,
        after: None,
        page: page(&[9], None),
    });
    assert_eq!(ids(&it.shell), [9]);
}

#[test]
fn a_page_that_fails_by_the_network_is_not_asked_at_every_frame() {
    let mut it = Played::new();
    it.shell.folders = vec![folder(4, 1, "INBOX", 100)];
    it.shell.open_folder(4);
    assert_eq!(it.take().len(), 1);
    it.say(failed("page", true));
    for _ in 0..10 {
        draw_list(&mut it.shell);
    }
    assert!(it.take().is_empty(), "une demande par image");
    // Et elle repart avec le service.
    it.say(Reply::Online);
    draw_list(&mut it.shell);
    let asked = it.take();
    assert!(asked.iter().any(|it| matches!(it, Request::Page { .. })));
}

/// Deux boîtes, donc l'accueil, dont la première page est refusée.
fn home_refused() -> Played {
    let mut it = Played::new();
    it.shell
        .know_folders(vec![folder(4, 1, "INBOX", 100), folder(6, 2, "INBOX", 100)]);
    it.shell.open_folder(HOME);
    assert_eq!(it.take().len(), 1);
    it.say(failed("page", false));
    it
}

/// Un refus passager n'est pas un service trop ancien.
#[test]
fn a_page_refused_once_keeps_the_joined_inbox_and_can_be_asked_again() {
    let mut it = home_refused();
    assert_eq!(
        it.shell.current,
        Some(HOME),
        "une autre boîte s'est ouverte"
    );
    assert!(it.shell.home.is_some(), "retirée jusqu'au redémarrage");
    for _ in 0..10 {
        draw_list(&mut it.shell);
    }
    assert!(it.take().is_empty(), "une demande par image");
    it.shell.open_folder(HOME);
    it.say(Reply::Page {
        folder: HOME,
        after: None,
        page: page(&[9], None),
    });
    assert_eq!(ids(&it.shell), [9]);
}

#[test]
fn a_refused_page_says_it_in_the_list_with_the_gesture_to_retry() {
    let mut it = home_refused();
    let mut screen = Screen::new();
    let mut frame =
        |it: &mut Played, events| screen.frame(0.3, events, |ui| it.shell.list_pane(ui));
    frame(&mut it, Vec::new());
    let texts = frame(&mut it, Vec::new());
    let refused = texts
        .iter()
        .filter(|it| it.0.contains("n'a pas répondu"))
        .count();
    assert_eq!(refused, 1, "{texts:?}");
    assert!(
        !texts.iter().any(|it| it.0.contains("Aucun message")),
        "{texts:?}"
    );
    frame(&mut it, click(place(&texts, "Réessayer")));
    let asked = it.take();
    assert!(
        matches!(asked[..], [Request::Page { folder: HOME, .. }]),
        "{asked:?}"
    );
}

#[test]
fn a_service_too_old_to_join_the_inboxes_opens_the_first_and_stops_proposing_it() {
    let mut it = home_refused();
    it.say(Reply::HomeUnknown);
    assert_eq!(it.shell.current, Some(4));
    it.say(Reply::Folders(it.shell.folders.clone()));
    assert!(it.shell.home.is_none());
}

fn told(it: &Played) -> &str {
    it.shell.status.as_ref().map_or("", |it| it.1.as_str())
}

/// Au premier écran comme au premier clic : sans un mot, une partie du courrier manquerait.
#[test]
fn a_service_that_cannot_join_the_inboxes_says_so_once() {
    let first = |folders: Vec<dto::Folder>, folder| Reply::Bootstrap {
        folders,
        folder,
        page: page(&[1], None),
    };
    let two = || vec![folder(4, 1, "INBOX", 1), folder(6, 2, "INBOX", 1)];
    let words = "réunir vos boîtes de réception";
    let mut it = Played::new();
    it.say(first(two(), 4));
    assert!(told(&it).contains(words), "{}", told(&it));
    assert_eq!(it.shell.current, Some(4));
    it.shell.status = None;
    it.say(Reply::HomeUnknown);
    assert_eq!(told(&it), "", "redit");

    let mut it = home_refused();
    it.say(Reply::HomeUnknown);
    assert!(told(&it).contains(words), "{}", told(&it));

    // Le contrôle : une seule boîte, ou des boîtes réunies.
    for reply in [first(vec![folder(4, 1, "INBOX", 1)], 4), first(two(), HOME)] {
        let mut it = Played::new();
        it.say(reply);
        assert_eq!(told(&it), "");
    }
}

/// Le service mis à jour pendant que l'application reste ouverte.
#[test]
fn what_an_old_service_could_not_do_is_asked_again_when_it_returns() {
    use crate::filing::{Answer, Ask};
    let outdated = || {
        Reply::Moves(Answer::Failed {
            ask: Box::new(Ask::Attention),
            message: String::new(),
            transport: false,
            unread: false,
            outdated: true,
        })
    };
    let is_attention = |it: &Request| matches!(it, Request::Moves(Ask::Attention));
    let is_status = |it: &Request| matches!(it, Request::SemanticStatus);
    let is_joined = |it: &Request| matches!(it, Request::JoinedInbox);

    let no_pieces = |it: &mut Played| {
        let refused = crate::fetching::Outcome::Failed {
            reason: crate::fetching::Reason::Outdated,
            saving: true,
            message: String::new(),
        };
        it.shell.parts.arrived(1, 0, refused);
        assert!(it.shell.parts.is_outdated());
    };

    let mut it = home_refused();
    it.say(Reply::HomeUnknown);
    it.say(outdated());
    no_pieces(&mut it);
    it.say(failed("sens", false));
    it.say(Reply::Page {
        folder: 4,
        after: None,
        page: page(&[1, 2], None),
    });
    it.shell.selected = Some(1);
    it.shell.hello = Some(super::panes::tests::hello());
    it.take();
    it.say(Reply::Changed);
    let asked = it.take();
    assert!(
        !asked.iter().any(|it| is_attention(it) || is_status(it)),
        "le contrôle : retenu comme trop ancien — {asked:?}"
    );

    // Revenu, il se présente et se fait redemander chaque chose.
    for updated in [false, true] {
        it.shell.status = None;
        it.say(Reply::Online);
        assert!(!it.shell.parts.is_outdated(), "pièces, {updated}");
        let asked = it.take();
        assert!(asked.iter().any(|it| matches!(it, Request::Hello)));
        for (name, there) in [
            ("rangement", asked.iter().any(is_attention)),
            ("sens", asked.iter().any(is_status)),
            ("accueil", asked.iter().any(is_joined)),
        ] {
            assert!(there, "{name}, {updated} : {asked:?}");
        }
        if updated {
            it.say(Reply::Moves(Answer::Attention(Vec::new())));
            it.say(Reply::HomeKnown);
        } else {
            // Toujours ancien : rien n'est proposé, et rien n'est redit.
            it.say(outdated());
            it.say(failed("sens", false));
            it.say(Reply::HomeUnknown);
            no_pieces(&mut it);
            it.take();
        }
        assert_eq!(told(&it), "");
        assert_eq!(it.shell.home.is_some(), updated);
        // Ce qu'on regardait n'a pas bougé.
        assert_eq!(it.shell.current, Some(4));
        assert_eq!(it.shell.selected, Some(1));
        assert_eq!(ids(&it.shell), [1, 2]);
        it.take();
        it.say(Reply::Changed);
        let asked = it.take();
        assert_eq!(asked.iter().any(is_attention), updated, "{asked:?}");
        assert_eq!(asked.iter().any(is_status), updated, "{asked:?}");
    }
    // Rien de trop ancien : le retour ne redemande rien de tout ça.
    it.say(Reply::Online);
    let asked = it.take();
    assert!(
        !asked.iter().any(|it| is_status(it) || is_joined(it)),
        "{asked:?}"
    );
}

/// Le premier écran n'a eu que les dossiers : l'accueil se demande encore, une fois.
#[test]
fn a_first_screen_without_its_page_asks_for_the_joined_inbox() {
    let mut it = Played::new();
    it.shell.current = None;
    it.say(Reply::Folders(vec![
        folder(4, 1, "INBOX", 1),
        folder(6, 2, "INBOX", 1),
    ]));
    assert_eq!(it.shell.current, Some(HOME));
    let pages = |it: &Request| matches!(it, Request::Page { folder: HOME, .. });
    assert_eq!(it.take().iter().filter(|it| pages(it)).count(), 1);
}

#[test]
fn a_search_by_meaning_that_fails_is_not_repeated_without_end() {
    let mut it = Played::new();
    it.shell.query = "facture".to_owned();
    it.shell.results = Some(Vec::new());
    it.shell.semantic_retry = Some((
        Instant::now(),
        super::seeking::tests::plain("facture", false),
        30,
    ));
    let ctx = egui::Context::default();
    // En fenêtre étroite, quelqu'un lit un résultat : la reprise ne l'en chasse pas.
    it.shell.reader_front = true;
    it.shell.retry_semantic(&ctx);
    assert_eq!(it.take().len(), 1, "le contrôle : la reprise part");
    assert!(it.shell.reader_front, "chassé du message qu'il lisait");
    it.say(failed("recherche", false));
    for _ in 0..10 {
        it.shell.retry_semantic(&ctx);
    }
    assert!(it.take().is_empty());
}

#[test]
fn a_draft_refused_behind_another_can_be_seen_and_reopened() {
    let mut it = Played::new();
    it.shell.compose = Some(written("la réponse", None, 2));
    it.say(Reply::SaveFailed {
        draft: Box::new(written("trois paragraphes", None, 1)),
        message: "ce compte n'existe plus".to_owned(),
        transport: false,
    });
    click_draft(&mut it.shell, "Rouvrir");
    let compose = it.shell.compose.as_ref().unwrap();
    assert_eq!(compose.text, "trois paragraphes");
    // Celui qui était ouvert est rangé, pas perdu.
    assert_eq!(it.saved(), ["la réponse"]);
}

#[test]
fn a_piece_that_failed_is_said_in_the_message_and_holds_the_send() {
    let mut it = Played::new();
    it.shell.compose = Some(written("voir la pièce jointe", None, 1));
    it.shell.flight.attach(1);
    it.say(Reply::AttachFailed {
        window: 1,
        message: "releve.pdf : lecture refusée".to_owned(),
        transport: false,
    });
    let mut screen = Screen::new();
    let mut draw = |events| {
        let mut pending = Pending::default();
        let mut draft = it.shell.compose.clone().unwrap();
        let texts = screen.frame(0.6, events, |ui| {
            it.shell.compose_form(ui, &mut draft, &mut pending);
        });
        (texts, pending.send)
    };
    draw(Vec::new());
    let (texts, _) = draw(Vec::new());
    assert!(
        texts.iter().any(|it| it.0.contains("releve.pdf")),
        "{texts:?}"
    );
    let send = texts.iter().find(|it| it.0.starts_with("Envoyer")).unwrap();
    assert!(!draw(click(send.1)).1, "parti sans sa pièce");
}

/// Combien d'envois ont été demandés depuis la dernière fois.
fn sends(it: &Played) -> usize {
    let asked = it.take();
    asked
        .iter()
        .filter(|it| matches!(it, Request::Send(_)))
        .count()
}

#[test]
fn a_draft_kept_while_its_message_leaves_goes_with_it() {
    // L'envoi a son propre fil : la fenêtre fermée pendant qu'il voyage est rangée **avant** qu'il
    // ne réponde. Restée dans les brouillons, elle ferait envoyer le message deux fois.
    let deleted = |it: &Played| {
        let asked = it.take().into_iter().filter_map(|it| match it {
            Request::DeleteDraft { id } => Some(id),
            _ => None,
        });
        asked.collect::<Vec<_>>()
    };
    let kept = |it: &mut Played| {
        it.shell.flight.send(1, None);
        it.shell.sending = Some(written("parti", None, 1));
        it.shell.flight.save(1);
        it.say(Reply::Saved {
            window: 1,
            id: Some(9),
        });
        assert!(deleted(it).is_empty());
    };
    let queued = || {
        Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: Vec::new(),
            hold: 10,
        }))
    };
    let mut it = Played::new();
    kept(&mut it);
    it.say(queued());
    assert_eq!(deleted(&it), [9]);

    // Refusé, c'est ce brouillon qui sauve la frappe — y compris de l'envoi suivant.
    let mut it = Played::new();
    kept(&mut it);
    it.say(Reply::Failed {
        what: "envoi",
        message: "refusé".to_owned(),
        transport: false,
    });
    it.shell.flight.send(2, None);
    it.say(queued());
    assert!(deleted(&it).is_empty());
}

fn in_queue() -> Reply {
    Reply::Queued(Box::new(dto::Queued {
        id: 3,
        size: 1,
        recipients: Vec::new(),
        hold: 10,
    }))
}

/// Le message de la fenêtre 1 part, et sa fenêtre est fermée.
fn leaving(draft: Option<i64>) -> Played {
    let mut it = Played::new();
    it.shell.flight.send(1, draft);
    it.shell.sending = Some(written("parti", draft, 1));
    it.shell.flight.save(1);
    it
}

fn deletions(it: &Played) -> Vec<i64> {
    let asked = it.take().into_iter().filter_map(|it| match it {
        Request::DeleteDraft { id } => Some(id),
        _ => None,
    });
    asked.collect()
}

#[test]
fn a_message_on_its_way_is_not_reopened_from_the_drafts() {
    // Rouvert, il n'attendrait qu'un clic pour partir une seconde fois.
    for draft in [None, Some(9)] {
        let mut it = leaving(draft);
        let id = Some(9);
        it.say(Reply::Saved { window: 1, id });
        it.take();
        it.shell.drafts = vec![listed(9, "parti")];
        click_draft(&mut it.shell, "Brouillon 9");
        it.answer_drafts(&[listed(9, "parti")]);
        assert!(it.shell.compose.is_none(), "rouvert pendant qu'il part");

        // En file, et sa suppression pas encore faite.
        it.say(in_queue());
        assert_eq!(deletions(&it), [9]);
        click_draft(&mut it.shell, "Brouillon 9");
        it.answer_drafts(&[listed(9, "parti")]);
        assert!(it.shell.compose.is_none(), "rouvert alors qu'il est parti");
    }

    // Le contrôle : refusé, il se rouvre.
    let mut it = leaving(None);
    let id = Some(9);
    it.say(Reply::Saved { window: 1, id });
    it.say(Reply::Failed {
        what: "envoi",
        message: "refusé".to_owned(),
        transport: false,
    });
    it.take();
    it.shell.drafts = vec![listed(9, "parti")];
    click_draft(&mut it.shell, "Brouillon 9");
    it.answer_drafts(&[listed(9, "parti")]);
    assert_eq!(it.shell.compose.as_ref().unwrap().text, "parti");
}

#[test]
fn a_message_in_the_queue_leaves_no_copy_to_send_again() {
    // Le brouillon n'a pas pu se ranger ; l'envoi, lui, est passé. Avant ou après lui.
    for (transport, before) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut it = leaving(None);
        let refused = Reply::SaveFailed {
            draft: Box::new(written("parti", None, 1)),
            message: "coupé".to_owned(),
            transport,
        };
        if before {
            it.say(refused);
            it.say(in_queue());
        } else {
            it.say(in_queue());
            it.say(refused);
        }
        assert!(it.shell.compose.is_none(), "{transport} {before}");
        assert!(it.shell.unsaved.is_empty(), "{transport} {before}");
    }
    // Le contrôle : sans mise en file, c'est le seul exemplaire.
    let mut it = leaving(None);
    it.say(Reply::SaveFailed {
        draft: Box::new(written("parti", None, 1)),
        message: "coupé".to_owned(),
        transport: true,
    });
    assert_eq!(it.shell.unsaved.len(), 1);
    it.shell.reopen_unsaved(0);
    assert!(it.shell.compose.is_none(), "rouvert pendant qu'il part");
    assert_eq!(it.shell.unsaved.len(), 1);
}

/// Le message est peut-être en file : « Envoi : réponse inattendue » invitait à l'envoyer deux fois.
#[test]
fn an_unreadable_answer_to_a_send_is_said_as_unknown_and_sends_nothing_again() {
    let told = |it: &Played| it.shell.status.as_ref().unwrap().1.clone();
    let mut it = leaving(None);
    it.shell.compose = Some(written("trois paragraphes", None, 1));
    it.shell.last_sent = None;
    it.say(Reply::Unsure { what: "envoi" });
    let said = told(&it);
    assert!(said.contains("peut-être déjà en train de partir"), "{said}");
    assert!(
        said.contains("« Boîte d'envoi » avant de le renvoyer"),
        "{said}"
    );
    assert_eq!(it.shell.offline, None, "il a répondu");
    // Rien d'écrit n'est perdu, et la fenêtre sert encore.
    let open = it.shell.compose.as_ref().unwrap();
    assert_eq!(open.text, "trois paragraphes");
    assert!(!it.shell.flight.is_sending());
    let mut asked = it.take();
    it.say(Reply::Online);
    it.say(Reply::Changed);
    asked.extend(it.take());
    assert!(asked.iter().any(|it| matches!(it, Request::Outbox)));
    assert!(
        !asked.iter().any(|it| matches!(it, Request::Send(_))),
        "{asked:?}"
    );

    // Et son annulation.
    let mut it = Played::new();
    it.say(Reply::Unsure { what: "annulation" });
    let said = told(&it);
    assert!(said.contains("part peut-être quand même"), "{said}");
    assert!(!it.shell.flight.is_cancelling());

    // Le contrôle : un refus reste un refus.
    let mut it = leaving(None);
    it.say(failed("envoi", false));
    assert!(told(&it).starts_with("Envoi : "), "{}", told(&it));
}

#[test]
fn a_draft_thrown_away_during_the_send_is_not_deleted_twice() {
    // Le store redonne le numéro d'un brouillon supprimé : la seconde suppression, à la mise en
    // file, emporterait celui qu'on a écrit entre-temps.
    let mut it = leaving(Some(9));
    let id = Some(9);
    it.say(Reply::Saved { window: 1, id });
    it.shell.delete_draft(9, false);
    it.say(Reply::DraftDeleted { id: 9 });
    it.take();
    it.say(in_queue());
    assert!(deletions(&it).is_empty());
}

#[test]
fn a_sent_draft_that_could_not_be_deleted_is_said() {
    let mut it = leaving(Some(9));
    it.say(in_queue());
    it.say(Reply::DraftKept {
        id: 9,
        message: "coupé".to_owned(),
        transport: true,
    });
    assert!(
        it.shell
            .status
            .as_ref()
            .unwrap()
            .1
            .contains("Ne le renvoyez pas")
    );
    assert_eq!(it.shell.cancellable, Some(3), "l'envoi s'annule encore");
    // Une seule demande : la première a pu aboutir sans le dire.
    assert_eq!(deletions(&it), [9]);
    it.say(Reply::Online);
    assert!(deletions(&it).is_empty());
}

#[test]
fn however_long_the_service_takes_a_message_is_sent_once() {
    // Un disque saturé a fait attendre la mise en file quarante-quatre secondes. Pendant ce temps,
    // la fenêtre le dit, et rien de ce qu'on y refait ne redemande l'envoi.
    let shortcut = || {
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }]
    };
    let mut it = Played::new();
    it.shell.compose = Some(written("une fois", None, 1));
    let mut desk = super::writing::tests::Desk::of(it, 1_280.0);
    desk.play_still();
    let at = place(&desk.play_still(), "Envoyer");
    assert_eq!(sends(&desk.it), 0, "rien n'est cliqué");

    // Le double clic d'abord : les deux dans la même image.
    desk.play([click(at), click(at)].concat());
    assert_eq!(sends(&desk.it), 1);
    for _ in 0..5 {
        let texts = desk.play(click(at));
        assert!(
            texts
                .iter()
                .any(|it| it.0.contains("Préparation de l'envoi")),
            "{texts:?}"
        );
        desk.play(shortcut());
    }
    assert_eq!(sends(&desk.it), 0, "l'envoi est redemandé");

    // Fermer, rouvrir ce qui a été rangé et recommencer : l'envoi en vol retient encore.
    desk.it.shell.compose = Some(written("une fois", Some(7), 2));
    for _ in 0..3 {
        desk.play(click(at));
        desk.play(shortcut());
    }
    assert_eq!(sends(&desk.it), 0, "le brouillon rouvert est parti aussi");

    // Le contrôle : une fois le premier refusé, le même geste envoie.
    desk.it.say(failed("envoi", false));
    desk.play_still();
    desk.play(shortcut());
    assert_eq!(sends(&desk.it), 1);
}

#[test]
fn a_signature_that_could_not_be_read_is_not_said_absent() {
    let mut it = Played::new();
    it.shell.compose = Some(written("bonjour", None, 1));
    let ctx = egui::Context::default();
    let mut screen = Screen::new();
    let mut says = |it: &mut Played| {
        let mut draft = it.shell.compose.clone().unwrap();
        it.shell.know_signature(draft.account);
        let shell = &it.shell;
        let texts = screen.frame(0.1, Vec::new(), |ui| {
            shell.compose_form(ui, &mut draft, &mut Pending::default());
        });
        texts.into_iter().map(|it| it.0 + "\n").collect::<String>()
    };
    let _ = ctx;
    says(&mut it);
    assert_eq!(it.take().len(), 1, "le contrôle : elle est demandée");
    let text = says(&mut it);
    assert!(
        !text.contains("aucune") && !text.contains("Ajouter"),
        "{text}"
    );
    it.say(failed("signature", false));
    let text = says(&mut it);
    assert!(text.contains("pas encore lue"), "{text}");
    assert!(
        !text.contains("aucune") && !text.contains("Ajouter"),
        "{text}"
    );
    it.take();
    // Elle est redemandée au retour du service, et l'absence se dit quand on la sait.
    it.say(Reply::Online);
    says(&mut it);
    let asked = it.take();
    assert!(
        asked
            .iter()
            .any(|it| matches!(it, Request::Signature { .. })),
        "{asked:?}"
    );
    it.say(Reply::Signature {
        account: 1,
        found: None,
    });
    assert!(!says(&mut it).contains("pas encore lue"));
}

#[test]
fn a_signature_that_could_not_be_written_can_be_tried_again() {
    let mut it = Played::new();
    let mut editor = crate::signature::Editor::new(1, None);
    editor.saving = true;
    it.shell.editor = Some(editor);
    it.say(failed("enregistrement de la signature", false));
    assert!(!it.shell.editor.as_ref().unwrap().saving);
}

/// Le nom de l'expéditeur vient de lui : il n'ajoute personne, et l'envoi ne voit que son adresse.
#[test]
fn a_hostile_sender_name_answers_to_one_address() {
    for name in [
        "Paul, pirate@exemple.invalid",
        "Paul \"le grand\"",
        "<pirate@exemple.invalid>",
        "Paul\r\nBcc: pirate@exemple.invalid",
        "Pa\u{202e}ul",
    ] {
        let mut it = Played::new();
        it.shell.message.as_mut().unwrap().row.from_name = Some(name.to_owned());
        it.shell.start_reply(false);
        let to = it.shell.compose.take().unwrap().to;
        assert_eq!(
            Compose::recipients(&to),
            ["a@exemple.fr"],
            "{name:?} : {to}"
        );
        assert!(!to.contains(char::is_control), "{to:?}");
    }
}

/// Une réponse suit `Reply-To`, et le dit quand il n'est pas l'expéditeur.
#[test]
fn an_answer_sent_elsewhere_than_to_the_sender_is_said() {
    let mut it = Played::new();
    let drawn = |shell: &Shell| {
        let message = shell.message.as_ref().unwrap();
        let texts = Screen::new().frame(0.1, Vec::new(), |ui| {
            header(
                ui,
                &message.row,
                Some(message),
                &crate::names::Names::default(),
            );
        });
        texts
            .into_iter()
            .any(|it| it.0.contains("Les réponses iront à"))
    };
    let answered = |shell: &mut Shell, to: &[&str]| {
        let message = shell.message.as_mut().unwrap();
        message.reply_to = to.iter().map(|it| (*it).to_owned()).collect();
        let said = drawn(shell);
        shell.start_reply(true);
        let compose = shell.compose.take().unwrap();
        (Compose::recipients(&compose.to), said, compose.notice)
    };
    // Rien à dire : pas de `Reply-To`, ou l'expéditeur lui-même.
    for same in [&[][..], &["A <A@exemple.fr>"][..]] {
        let (to, said, notice) = answered(&mut it.shell, same);
        assert_eq!(
            (to, said, notice),
            (vec!["a@exemple.fr".to_owned()], false, None)
        );
    }
    let (to, said, notice) = answered(&mut it.shell, &["a@exemple.fr <pirate@z.invalid>"]);
    assert_eq!(to, ["pirate@z.invalid"]);
    assert!(said && notice.unwrap().contains("a@exemple.fr"));
}

/// À qui part une réponse à ce message, et ce que la fenêtre en dit.
fn answered(from: &str, to: Vec<String>) -> (Vec<String>, String) {
    let mut it = Played::new();
    let message = it.shell.message.as_mut().unwrap();
    message.row.from = from.to_owned();
    message.reply_to = to;
    it.shell.start_reply(false);
    let compose = it.shell.compose.take().unwrap();
    let to = Compose::recipients(&compose.to);
    (to, compose.notice.unwrap_or_default())
}

fn endless() -> String {
    format!("{}@pirate.invalid", "x".repeat(1_000_000))
}

#[test]
fn an_endless_reply_to_never_fills_the_field() {
    let many = |count: usize| -> Vec<String> {
        (0..count)
            .map(|it| format!("\"Un nom\" <b{it}@z.invalid>"))
            .collect()
    };
    let (to, notice) = answered("a@exemple.invalid", many(100_000));
    assert_eq!(to.len(), ANSWERS_READ);
    assert_eq!(to[99], "b99@z.invalid");
    assert!(notice.contains("elles ne sont pas reprises"), "{notice}");
    // Le contrôle : cent tout juste, rien n'est laissé, et rien ne le prétend.
    let (to, notice) = answered("a@exemple.invalid", many(ANSWERS_READ));
    assert_eq!(to.len(), ANSWERS_READ);
    assert!(!notice.contains("reprises"), "{notice}");
}

/// Coupée, une adresse serait celle de quelqu'un d'autre : elle reste dehors, et c'est dit.
#[test]
fn an_endless_answer_address_is_left_out_and_said() {
    let to = vec![endless(), "b@z.invalid".to_owned()];
    let (to, notice) = answered("a@exemple.invalid", to);
    assert_eq!(to, ["b@z.invalid"]);
    assert!(notice.contains("elles ne sont pas reprises"), "{notice}");
    let (to, notice) = answered("a@exemple.invalid", vec![endless()]);
    assert!(to.is_empty() && notice.contains("à vous de choisir"));
}

#[test]
fn an_endless_sender_address_is_left_out_and_said() {
    let (to, notice) = answered(&endless(), Vec::new());
    assert!(to.is_empty() && notice.contains("n'est pas reprise"));
}

#[test]
fn an_endless_sender_address_does_not_fill_the_notice() {
    let (to, notice) = answered(&endless(), vec!["b@z.invalid".to_owned()]);
    assert_eq!(to, ["b@z.invalid"]);
    assert!(notice.len() < 400 && notice.contains("@pirate.invalid"));
}

/// Le défaut : « le message ne partira pas », et son texte n'était plus nulle part.
#[test]
fn a_cancelled_send_comes_back_to_the_screen() {
    let queued = || {
        Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: Vec::new(),
            hold: 10,
        }))
    };
    let cancelled = |cancelled, draft: Option<dto::Draft>| Reply::Cancelled {
        id: 3,
        cancelled,
        draft: draft.map(Box::new),
        missing: Vec::new(),
    };
    let sent = |it: &mut Played| {
        let compose = written("à relire", Some(7), 1);
        it.shell.flight.send(1, Some(7));
        it.shell.sending = Some(compose.clone());
        it.shell.compose = Some(compose);
        it.say(queued());
        assert!(it.shell.compose.is_none());
    };
    // Le service rend le brouillon, sous le numéro qu'il lui a donné.
    let mut it = Played::new();
    sent(&mut it);
    it.say(cancelled(true, Some(listed(8, "à relire"))));
    let compose = it.shell.compose.clone().unwrap();
    assert_eq!(
        (compose.text.as_str(), compose.draft),
        ("à relire", Some(8))
    );
    // Rangé de nouveau, il ne passe pas pour un message parti.
    it.take();
    it.say(Reply::Saved {
        window: compose.window,
        id: Some(8),
    });
    assert!(
        !it.take()
            .iter()
            .any(|it| matches!(it, Request::DeleteDraft { .. }))
    );

    // Une autre rédaction est ouverte : elle reste, et rien n'est rangé deux fois.
    let mut it = Played::new();
    sent(&mut it);
    it.shell.compose = Some(written("autre", None, 5));
    it.say(cancelled(true, Some(listed(8, "à relire"))));
    assert_eq!(it.shell.compose.as_ref().unwrap().text, "autre");
    assert!(it.saved().is_empty());

    // Un démon d'avant n'a rien rendu : la mémoire de la coquille, en brouillon neuf.
    let mut it = Played::new();
    sent(&mut it);
    it.say(cancelled(true, None));
    let compose = it.shell.compose.clone().unwrap();
    assert_eq!((compose.text.as_str(), compose.draft), ("à relire", None));
    let mut it = Played::new();
    sent(&mut it);
    it.shell.compose = Some(written("autre", None, 5));
    it.take();
    it.say(cancelled(true, None));
    assert_eq!(it.saved(), ["à relire"]);

    // Trop tard : il part, donc rien ne revient.
    let mut it = Played::new();
    sent(&mut it);
    it.say(cancelled(false, None));
    assert!(it.shell.compose.is_none());
}

/// La réponse d'une annulation peut précéder celle de l'envoi, qui a son propre fil : la ligne se voit
/// dans la file dès qu'elle est écrite. Un seul message revient, et rien n'est annoncé en file.
#[test]
fn a_send_cancelled_before_its_own_answer_leaves_one_draft() {
    for known in [true, false] {
        let mut it = Played::new();
        it.shell.flight.send(1, Some(7));
        it.shell.sending = Some(written("à relire", Some(7), 1));
        it.shell.flight.save(1);
        it.say(Reply::Saved {
            window: 1,
            id: Some(7),
        });
        it.say(Reply::Cancelled {
            id: 3,
            cancelled: true,
            draft: known.then(|| Box::new(listed(8, "à relire"))),
            missing: Vec::new(),
        });
        it.take();
        it.say(Reply::Queued(Box::new(dto::Queued {
            id: 3,
            size: 1,
            recipients: Vec::new(),
            hold: 10,
        })));
        let deleted: Vec<_> = it
            .take()
            .into_iter()
            .filter_map(|it| match it {
                Request::DeleteDraft { id } => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(deleted, [7]);
        let back = it.shell.compose.clone().unwrap();
        assert_eq!(back.text, "à relire");
        assert_eq!(back.draft, known.then_some(8));
        assert_eq!(it.shell.cancellable, None);
        let (_, said) = it.shell.status.clone().unwrap();
        assert!(said.contains("annulé"), "{said}");
        // Et si le vieux brouillon reste, on ne le dit pas en file.
        it.say(Reply::DraftKept {
            id: 7,
            message: "refusé".to_owned(),
            transport: false,
        });
        it.take();
        let (_, said) = it.shell.status.clone().unwrap();
        assert!(
            said.contains("non supprimé") && !said.contains("en file"),
            "{said}"
        );
    }
}

/// Le vrai service, le vrai store, et un disque qui retient l'envoi pendant que la fenêtre se range :
/// annulé, il reste **un** brouillon ; pris par le facteur avant l'annulation, il n'en reste aucun.
#[test]
fn a_draft_held_by_its_send_ends_as_one_draft_or_as_one_message() {
    use crate::worker::tests::PATIENCE;
    use mailcore::store::blobs::slow::Stall;

    fn until(shell: &mut Shell, wanted: impl Fn(&Shell) -> bool) {
        let started = std::time::Instant::now();
        while !wanted(shell) {
            assert!(started.elapsed() < PATIENCE, "rien n'arrive");
            std::thread::sleep(std::time::Duration::from_millis(5));
            shell.absorb();
        }
    }

    for (taken, stored) in [(false, false), (false, true), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path())
            .unwrap()
            .join("store");
        let account = sending_account(&root);
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        // C'est le test qui joue le facteur.
        service.postman.stop();
        let store = mailcore::Store::open(&root).unwrap();
        let mut shell = reading();
        shell.worker = Worker::start(
            crate::worker::Backend::Embedded(service.into()),
            std::sync::Arc::default(),
        );

        let window = shell.flight.open();
        let mut compose = written("à relire", None, window);
        compose.account = account;
        if stored {
            // Déjà dans les brouillons avant « Envoyer ».
            shell.compose = Some(compose.clone());
            shell.save_draft(compose.clone());
            until(&mut shell, |it| it.flight.saving() == 0);
            compose = shell.compose.take().unwrap();
            assert!(compose.draft.is_some());
        }
        let disk = Stall::new(&root);
        shell.flight.send(window, compose.draft);
        shell.sending = Some(compose.clone());
        shell.worker.ask(Request::Send(Box::new(compose.clone())));
        until(&mut shell, |_| disk.reached());
        // La fenêtre se ferme : elle se range, et son brouillon attend l'envoi.
        shell.save_draft(compose);
        until(&mut shell, |it| it.flight.saving() == 0);
        assert!(shell.flight.is_sending());
        assert_eq!(store.drafts().unwrap().len(), 1);
        assert!(store.outbox().unwrap().is_empty());

        drop(disk);
        until(&mut shell, |it| it.cancellable.is_some());
        let id = shell.cancellable.take().unwrap();
        if taken {
            let queued = mailcore::SendState::Queued;
            assert!(
                store
                    .claim_outgoing(mailcore::OutboxId(id), queued)
                    .unwrap()
            );
        }
        shell.flight.cancel();
        shell.worker.ask(Request::Cancel { id });
        // Le service sert dans l'ordre : l'effacement demandé à la mise en file est passé.
        until(&mut shell, |it| !it.flight.is_cancelling());

        let drafts = store.drafts().unwrap();
        assert_eq!(drafts.len(), usize::from(!taken), "{taken} {stored}");
        assert_eq!(store.outbox().unwrap().len(), usize::from(taken));
        assert_eq!(shell.compose.is_some(), !taken);
        if let Some(back) = &shell.compose {
            assert_eq!(back.text, "à relire");
            assert_eq!(back.draft, drafts[0].id.map(|it| it.0));
        }
    }
}

fn thread_of(ids: &[i64]) -> Box<dto::Thread> {
    Box::new(dto::Thread {
        count: ids.len(),
        rows: ids.iter().copied().map(row).collect(),
    })
}

fn found(ids: &[i64]) -> dto::Results {
    dto::Results {
        count: ids.len(),
        truncated: false,
        rows: ids.iter().copied().map(row).collect(),
        search_available: true,
        semantic: None,
    }
}

#[test]
fn the_thread_of_another_message_is_never_shown() {
    let mut it = Played::new();
    it.shell.open_message(2, false);
    let ask = asked_open(&it);
    it.say(opened_reply(ask, 2));
    let thread = || thread_of(&[1, 7]);
    it.say(Reply::Thread {
        of: 1,
        thread: thread(),
    });
    assert!(it.shell.thread.is_empty());
    it.say(Reply::Thread {
        of: 2,
        thread: thread(),
    });
    assert_eq!(it.shell.thread.len(), 2);
}

#[test]
fn the_exchange_lists_the_others_and_opens_them() {
    use super::writing::tests::{Desk, says};
    let row = |id| dto::Row {
        subject: format!("Sujet {id}"),
        ..row(id)
    };
    let mut desk = Desk::new();
    desk.it.shell.thread = [1, 7, 8].into_iter().map(row).collect();
    let texts = desk.play_still();
    let lines =
        |texts: &[(String, egui::Pos2)]| texts.iter().filter(|it| it.0 == "Sujet 7").count();
    assert!(says(&texts, "Dans le même échange"));
    assert_eq!(lines(&texts), 1, "{texts:?}");
    // Les siens se lisent « Vous », et seulement les siens.
    assert!(!says(&texts, "Vous"));
    desk.it.shell.accounts = vec![account(1, "a@exemple.fr")];
    desk.it.shell.names = crate::names::Names::of(&[], &desk.it.shell.accounts);
    let texts = desk.play_still();
    assert_eq!(
        texts.iter().filter(|it| it.0 == "Vous").count(),
        2,
        "{texts:?}"
    );
    desk.click("Sujet 7");
    assert_eq!(desk.it.shell.selected, Some(7));
    // Seul, un message n'a pas d'échange.
    let mut desk = Desk::new();
    desk.it.shell.thread = vec![row(1)];
    assert!(!says(&desk.play_still(), "Dans le même échange"));
}

/// « Vous » se décide sur l'adresse du compte. Le même mot, écrit par un inconnu, ne l'obtient pas.
#[test]
fn a_stranger_is_never_called_you_in_the_exchange() {
    use super::writing::tests::{Desk, says};
    let from = |id, address: &str, name: &str| dto::Row {
        from: address.to_owned(),
        from_name: Some(name.to_owned()),
        ..row(id)
    };
    let mut desk = Desk::new();
    desk.it.shell.accounts = vec![account(1, "moi@exemple.invalid")];
    desk.it.shell.names = crate::names::Names::of(&[], &desk.it.shell.accounts);
    for name in ["Vous", " vous ", "Vo\u{200b}us", "V o u s", "\u{200d}VOUS"] {
        desk.it.shell.thread = vec![row(1), from(7, "x@voleur.invalid", name)];
        let texts = desk.play_still();
        assert!(says(&texts, "x@voleur.invalid"), "{name:?} : {texts:?}");
        assert!(!says(&texts, name) && !says(&texts, "Vous"), "{name:?}");
    }
    // Le contrôle : le titulaire, quel que soit son nom, et un inconnu au nom ordinaire.
    desk.it.shell.thread = vec![
        row(1),
        from(7, "Moi@Exemple.invalid", "Dominique"),
        from(8, "c@fontaine.invalid", "Claire"),
    ];
    let texts = desk.play_still();
    assert!(says(&texts, "Vous") && says(&texts, "Claire"), "{texts:?}");
}

#[test]
fn a_search_that_was_left_never_takes_the_place_of_the_folder() {
    let mut it = Played::new();
    let answer = |query: &str| super::seeking::tests::old_answer(query, false, &found(&[]));
    it.shell.query = "facture".to_owned();
    it.shell.run_search();
    it.shell.open_folder(4);
    it.say(answer("facture"));
    assert!(it.shell.results.is_none());
    // Le contrôle : attendue, elle s'affiche — et dit ce qui a été cherché, pas la saisie.
    it.shell.run_search();
    it.shell.query = "facture mars".to_owned();
    it.say(answer("facture"));
    let texts = Screen::new().frame(0.1, Vec::new(), |ui| it.shell.list_pane(ui));
    let says = |text: &str| texts.iter().any(|it| it.0.contains(text));
    assert!(says("« facture »") && !says("mars"), "{texts:?}");
}

/// Le vrai service et le vrai store, servis une demande à la fois : c'est le test qui choisit
/// quand le fil sériel avance, et quand l'envoi — qui a le sien — répond.
pub(super) struct Real {
    pub it: Played,
    link: crate::worker::Link,
    pub store: mailcore::Store,
    waiting: VecDeque<Request>,
    /// Les suppressions que le service a reçues.
    deleted: Vec<i64>,
    account: i64,
    _dir: tempfile::TempDir,
}

impl Real {
    pub fn new() -> Self {
        Self::filled(|_| {})
    }

    /// Un store qui a déjà du courrier quand le service s'ouvre.
    pub fn filled(fill: impl FnOnce(&mailcore::Store)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8Path::from_path(dir.path())
            .unwrap()
            .join("store");
        let account = sending_account(&root);
        fill(&mailcore::Store::open(&root).unwrap());
        let service =
            maild::Service::open(&root, Vec::new(), maild::vectors::Launch::disabled()).unwrap();
        service.postman.stop();
        Self {
            it: Played::new(),
            link: link(&service),
            store: mailcore::Store::open(&root).unwrap(),
            waiting: VecDeque::new(),
            deleted: Vec::new(),
            account,
            _dir: dir,
        }
    }

    fn collect(&mut self) {
        self.waiting.extend(self.it.take());
    }

    /// L'envoi, sur son fil : il double tout ce qui attend.
    pub fn serve_the_send(&mut self) {
        self.collect();
        let at = self
            .waiting
            .iter()
            .position(|it| matches!(it, Request::Send(_)))
            .unwrap();
        let request = self.waiting.remove(at).unwrap();
        let reply = crate::worker::serve(&mut self.link, request);
        self.it.say(reply);
        self.collect();
    }

    /// Le fil sériel : tout ce qui attend, dans l'ordre, chaque réponse lue aussitôt.
    pub fn serve_the_rest(&mut self) {
        self.collect();
        while let Some(request) = self.waiting.pop_front() {
            assert!(!matches!(request, Request::Send(_)));
            if let Request::DeleteDraft { id } = &request {
                self.deleted.push(*id);
            }
            let reply = crate::worker::serve(&mut self.link, request);
            self.it.say(reply);
            self.collect();
        }
    }

    pub fn bodies(&self) -> Vec<(i64, String)> {
        let drafts = self.store.drafts().unwrap();
        drafts
            .into_iter()
            .map(|it| (it.id.unwrap().0, it.body))
            .collect()
    }

    /// Un message rangé puis envoyé ; rend sa fenêtre telle qu'elle est pendant l'envoi.
    pub fn send_a_stored_draft(&mut self, text: &str) -> Compose {
        let window = self.it.shell.flight.open();
        let mut compose = written(text, None, window);
        compose.account = self.account;
        self.it.shell.compose = Some(compose.clone());
        self.it.shell.save_draft(compose);
        self.serve_the_rest();
        let compose = self.it.shell.compose.clone().unwrap();
        assert!(compose.draft.is_some());
        self.it.shell.flight.send(window, compose.draft);
        self.it.shell.sending = Some(compose.clone());
        self.it
            .shell
            .worker
            .ask(Request::Send(Box::new(compose.clone())));
        compose
    }

    fn write(&mut self, text: &str) -> Compose {
        let window = self.it.shell.flight.open();
        let mut compose = written(text, None, window);
        compose.account = self.account;
        compose
    }

    fn cancel(&mut self) {
        let id = self.it.shell.cancellable.take().unwrap();
        self.it.shell.flight.cancel();
        self.it.shell.worker.ask(Request::Cancel { id });
    }

    pub fn said(&self) -> String {
        self.it.shell.status.clone().unwrap().1
    }
}

/// Le brouillon d'un message parti s'efface une fois : une seconde suppression, servie plus tard,
/// passerait après l'annulation. `late` : l'enregistrement de la fermeture attend derrière un service
/// occupé, et l'envoi, qui a son fil, répond le premier.
#[test]
fn a_message_brought_back_is_deleted_by_nobody() {
    for late in [false, true] {
        let mut it = Real::new();
        let sent = it.send_a_stored_draft("à relire");
        let stored = sent.draft.unwrap();
        // La fenêtre se ferme pendant l'envoi : elle se range.
        it.it.shell.compose = None;
        it.it.shell.save_draft(sent);
        if !late {
            it.collect();
            let send = it.waiting.pop_front().unwrap();
            assert!(matches!(send, Request::Send(_)));
            it.serve_the_rest();
            it.waiting.push_back(send);
        }
        it.serve_the_send();
        // Une autre rédaction est ouverte, et il annule.
        it.it.shell.compose = Some(it.write("tout autre chose"));
        it.cancel();
        it.serve_the_rest();
        assert_eq!(it.deleted, [stored], "{late}");
        assert!(it.said().contains("le message est dans les brouillons"));
        assert!(it.store.outbox().unwrap().is_empty());
        let left = it.bodies();
        assert!(
            left.iter().any(|it| it.1 == "à relire"),
            "{late} : {left:?}"
        );
    }
}

#[test]
fn a_draft_stored_after_the_send_is_not_deleted_with_it() {
    let mut it = Real::new();
    let sent = it.send_a_stored_draft("parti");
    let stored = sent.draft.unwrap();
    it.it.shell.compose = None;
    it.it.shell.save_draft(sent);
    it.serve_the_send();
    let next = it.write("un message neuf");
    it.it.shell.save_draft(next);
    it.serve_the_rest();
    assert_eq!(it.deleted, [stored]);
    let left: Vec<String> = it.bodies().into_iter().map(|it| it.1).collect();
    assert_eq!(left, ["un message neuf"]);
    assert_eq!(it.store.outbox().unwrap().len(), 1);
}

/// « Supprimer » pendant que le même brouillon se range et que son message part.
#[test]
fn a_draft_thrown_away_before_it_is_stored_is_deleted_once() {
    for sent_first in [false, true] {
        let mut it = Real::new();
        let sent = it.send_a_stored_draft("parti");
        let id = sent.draft.unwrap();
        it.it.shell.compose = None;
        it.it.shell.save_draft(sent);
        it.it.shell.delete_draft(id, false);
        let next = it.write("un message neuf");
        it.it.shell.save_draft(next);
        it.collect();
        let send = it.waiting.pop_front().unwrap();
        assert!(matches!(send, Request::Send(_)));
        if sent_first {
            it.waiting.push_front(send);
            it.serve_the_send();
        } else {
            it.serve_the_rest();
            it.waiting.push_back(send);
            it.serve_the_send();
        }
        it.serve_the_rest();
        assert_eq!(it.deleted, [id], "{sent_first}");
        let left: Vec<String> = it.bodies().into_iter().map(|it| it.1).collect();
        assert_eq!(left, ["un message neuf"], "{sent_first}");
    }
}

/// Le contrôle : un enregistrement servi **après** la suppression recrée le brouillon, sous un autre
/// numéro. Celui-là s'efface aussi, sinon un message parti réapparaît parmi les brouillons.
#[test]
fn a_draft_recreated_by_a_late_save_goes_with_its_message() {
    let mut it = Real::new();
    let sent = it.send_a_stored_draft("parti");
    let id = sent.draft.unwrap();
    it.it.shell.compose = None;
    it.it.shell.delete_draft(id, false);
    it.it.shell.save_draft(sent);
    it.serve_the_send();
    it.serve_the_rest();
    assert_eq!(it.deleted.len(), 2);
    assert_ne!(it.deleted[1], id);
    assert!(it.bodies().is_empty());
}

/// Un envoi dont le service écrit encore le contenu : dit, compté, et sans geste qui ne marcherait pas.
#[test]
fn a_send_being_prepared_is_shown_without_any_gesture() {
    let line = |state: &str| -> dto::Outgoing {
        serde_json::from_value(serde_json::json!({
            "id": -1, "account": 1, "sender": "", "recipients": ["b@exemple.invalid"],
            "state": state, "doubtful": false, "attempts": 0, "queued_at": 0,
            "last_error": "Attendez avant de le renvoyer.", "resendable": false,
        }))
        .unwrap()
    };
    let texts = |state: &str| {
        let mut it = Played::new();
        it.shell.outbox = vec![line(state)];
        assert_eq!(it.shell.waiting(), super::column::Mark::Count(1), "{state}");
        let mut screen = Screen::new();
        screen.frame(0.1, Vec::new(), |ui| it.shell.outbox_view(ui));
        let texts = screen.frame(0.1, Vec::new(), |ui| it.shell.outbox_view(ui));
        let texts: Vec<String> = texts.into_iter().map(|it| it.0).collect();
        texts.join("\n")
    };
    let preparing = texts(dto::PREPARING);
    assert!(
        preparing.contains("EN PRÉPARATION") && preparing.contains("Attendez avant de le renvoyer")
    );
    let gestures = ["Annuler l'envoi", "Voir la source"];
    assert!(
        !gestures.iter().any(|it| preparing.contains(it)),
        "{preparing}"
    );
    // Le contrôle : en file, la même ligne les a.
    let queued = texts("queued");
    assert!(gestures.iter().all(|it| queued.contains(it)), "{queued}");
}

/// Une pièce n'a pas suivi : l'écran la nomme, et le message ne repart pas sans elle en silence — même
/// rouvert plus tard.
#[test]
fn a_cancelled_message_names_the_piece_it_lost() {
    for busy in [false, true] {
        let mut it = Played::new();
        it.shell.compose = busy.then(|| written("autre", None, 5));
        it.say(Reply::Cancelled {
            id: 3,
            cancelled: true,
            draft: Some(Box::new(listed(8, "à relire"))),
            missing: vec!["devis.pdf".to_owned()],
        });
        let (tone, said) = it.shell.status.clone().unwrap();
        assert!(
            tone == theme::Tone::Attention && said.contains("sans sa pièce devis.pdf"),
            "{said}"
        );
        let reopen = |it: &mut Played| {
            it.shell.compose = None;
            it.shell.replace_compose(listed(8, "à relire"));
            it.shell.compose.clone().unwrap().missing
        };
        if !busy {
            assert_eq!(it.shell.compose.as_ref().unwrap().missing, ["devis.pdf"]);
        }
        assert_eq!(reopen(&mut it), ["devis.pdf"], "{busy}");
        // « Continuer sans », puis rangé : elle n'est plus réclamée.
        let mut kept = it.shell.compose.take().unwrap();
        kept.missing.clear();
        it.shell.save_draft(kept);
        assert!(reopen(&mut it).is_empty(), "{busy}");
    }
}

/// Relu en partie : c'est dit, et le message ne repart pas avant qu'on l'ait vérifié.
#[test]
fn a_cancelled_message_read_in_part_says_so() {
    let mut it = Played::new();
    it.say(Reply::Cancelled {
        id: 3,
        cancelled: true,
        draft: Some(Box::new(listed(8, "à relire"))),
        missing: vec!["devis.pdf".to_owned(), dto::PARTLY_READ.to_owned()],
    });
    let (tone, said) = it.shell.status.clone().unwrap();
    assert!(
        tone == theme::Tone::Attention && said.contains("pas pu être relu en entier"),
        "{said}"
    );
    // La rédaction refuse l'envoi tant que cette liste n'est pas vide.
    assert_eq!(it.shell.compose.as_ref().unwrap().missing.len(), 2);
}

/// Un fichier dont le nom se lit dans la phrase ne la fait pas disparaître : elle ne parle pas de lui.
#[test]
fn a_file_named_like_the_warning_does_not_clear_it() {
    for name in ["texte", "objet", "a"] {
        let mut it = Played::new();
        it.say(Reply::Cancelled {
            id: 3,
            cancelled: true,
            draft: Some(Box::new(listed(8, "à relire"))),
            missing: vec!["devis.pdf".to_owned(), dto::PARTLY_READ.to_owned()],
        });
        assert!(dto::PARTLY_READ.contains(name));
        let window = it.shell.compose.as_ref().unwrap().window;
        let attached = |filename: &str| Reply::Attached {
            window,
            attached: Box::new(dto::Attached {
                filename: filename.to_owned(),
                blob: "00".repeat(32),
                size: 3,
            }),
        };
        it.say(attached(name));
        let missing = |it: &Played| it.shell.compose.as_ref().unwrap().missing.clone();
        assert_eq!(missing(&it), ["devis.pdf", dto::PARTLY_READ], "{name}");
        // Le contrôle : la pièce qui manquait, elle, ne manque plus.
        it.say(attached("devis.pdf"));
        assert_eq!(missing(&it), [dto::PARTLY_READ], "{name}");
    }
}

#[test]
fn a_second_cancel_does_not_say_that_the_message_is_leaving() {
    let mut it = Real::new();
    it.send_a_stored_draft("à relire");
    it.serve_the_send();
    let id = it.it.shell.cancellable.unwrap();
    it.cancel();
    it.it.shell.flight.cancel();
    it.it.shell.worker.ask(Request::Cancel { id });
    it.serve_the_rest();
    assert!(it.said().starts_with("Envoi annulé"), "{}", it.said());
    assert!(!it.it.shell.flight.is_cancelling());
    assert!(it.store.outbox().unwrap().is_empty());

    // Le contrôle : pris par le facteur, c'est bien trop tard.
    let mut it = Real::new();
    it.send_a_stored_draft("parti");
    it.serve_the_send();
    let id = mailcore::OutboxId(it.it.shell.cancellable.unwrap());
    let queued = mailcore::SendState::Queued;
    assert!(it.store.claim_outgoing(id, queued).unwrap());
    it.cancel();
    it.serve_the_rest();
    assert!(it.said().contains("Trop tard"), "{}", it.said());
}

/// Un autre poste l'a annulé d'abord : « Trop tard » ferait croire qu'il est parti.
#[test]
fn a_message_cancelled_from_elsewhere_is_not_said_to_be_leaving() {
    let mut it = Real::new();
    it.send_a_stored_draft("à relire");
    it.serve_the_send();
    let id = mailcore::OutboxId(it.it.shell.cancellable.unwrap());
    it.store.recall_outgoing(id, 1).unwrap();
    it.cancel();
    it.serve_the_rest();
    let said = it.said();
    assert!(!said.contains("Trop tard"), "{said}");
    assert!(said.contains("n'attend plus de partir"), "{said}");
    assert!(!it.it.shell.flight.is_cancelling());
    assert_eq!(it.bodies().len(), 1, "le brouillon rendu à l'autre poste");
}
