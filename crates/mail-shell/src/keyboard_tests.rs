//! Le clavier dans la fenêtre entière, avec les évènements que le système envoie vraiment : la
//! touche, puis son texte, et la répétition d'une touche qu'on tient.

#![allow(clippy::unwrap_used)]

use egui::accesskit;

use super::answers::{Played, listed, written};
use super::moving::tests::played;
use super::*;
use crate::settle::tests::{click, key, place, texts_of};

/// Un élément tel qu'un lecteur d'écran le reçoit.
#[derive(Debug, Clone)]
struct Node {
    id: accesskit::NodeId,
    node: accesskit::Node,
}

/// La fenêtre, comme `Shell::ui` la dessine, et ce que le système en sait.
struct Hands {
    it: Played,
    ctx: egui::Context,
    size: egui::Vec2,
    time: f64,
    texts: Vec<(String, egui::Pos2)>,
    nodes: Vec<Node>,
    focus: accesskit::NodeId,
    /// Les cadres peints, et leur couleur.
    edges: Vec<(egui::Rect, egui::Stroke)>,
}

impl Hands {
    fn on(it: Played) -> Self {
        let ctx = egui::Context::default();
        theme::install(&ctx);
        ctx.enable_accesskit();
        let mut hands = Self {
            it,
            ctx,
            size: egui::vec2(1_280.0, 1_000.0),
            time: 10.0,
            texts: Vec::new(),
            nodes: Vec::new(),
            focus: accesskit::NodeId(0),
            edges: Vec::new(),
        };
        hands.rest();
        hands
    }

    /// Une seule image.
    fn frame(&mut self, events: Vec<egui::Event>) {
        self.time += 0.1;
        let input = egui::RawInput {
            time: Some(self.time),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            events,
            ..egui::RawInput::default()
        };
        let shell = &mut self.it.shell;
        let mut output = self.ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            shell.panes(ui);
            shell.source_window(&ctx);
            shell.keyboard(&ctx);
            shell.link_window(&ctx);
            shell.closing_window(&ctx);
        });
        self.texts = texts_of(&output);
        let edge = |it: &egui::epaint::ClippedShape| match &it.shape {
            egui::Shape::Rect(it) if it.stroke.width > 0.0 => Some((it.rect, it.stroke)),
            _ => None,
        };
        self.edges = output.shapes.iter().filter_map(edge).collect();
        let update = output.platform_output.accesskit_update.take().unwrap();
        self.focus = update.focus;
        self.nodes = update
            .nodes
            .into_iter()
            .map(|(id, node)| Node { id, node })
            .collect();
        output.drop_without_applying_deltas();
    }

    /// Laisse l'écran se poser.
    fn rest(&mut self) {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
    }

    /// Une touche frappée comme le système la rend : `text` est ce qu'elle écrit.
    fn strike(&mut self, it: egui::Key, text: Option<&str>) {
        let event = |pressed| egui::Event::Key {
            key: it,
            physical_key: Some(it),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut events = vec![event(true)];
        events.extend(text.map(|it| egui::Event::Text(it.to_owned())));
        self.frame(events);
        self.frame(vec![event(false)]);
        self.rest();
    }

    fn press(&mut self, it: egui::Key) {
        self.strike(it, None);
    }

    fn press_with(&mut self, it: egui::Key, modifiers: egui::Modifiers) {
        let event = |pressed| egui::Event::Key {
            key: it,
            physical_key: Some(it),
            pressed,
            repeat: false,
            modifiers,
        };
        self.frame(vec![
            egui::Event::ModifiersChanged(modifiers),
            event(true),
            event(false),
            egui::Event::ModifiersChanged(egui::Modifiers::NONE),
        ]);
        self.rest();
    }

    fn click(&mut self, label: &str) {
        self.rest();
        let at = place(&self.texts, label);
        self.frame(click(at));
        self.rest();
    }

    fn shows(&self, label: &str) -> bool {
        self.texts.iter().any(|it| it.0 == label)
    }

    /// Le nom de ce qui a le focus.
    fn focused(&self) -> Option<String> {
        let node = self.nodes.iter().find(|it| it.id == self.focus)?;
        Some(self.name(&node.node))
    }

    fn name(&self, node: &accesskit::Node) -> String {
        let by: Vec<_> = node
            .labelled_by()
            .iter()
            .filter_map(|id| self.nodes.iter().find(|it| it.id == *id))
            .filter_map(|it| it.node.label().or_else(|| it.node.value()))
            .collect();
        if by.is_empty() {
            node.label().unwrap_or_default().to_owned()
        } else {
            by.join(" ")
        }
    }

    /// Avance avec Tab jusqu'à cet élément.
    fn tab_to(&mut self, label: &str) {
        for _ in 0..80 {
            self.press(egui::Key::Tab);
            if self.focused().is_some_and(|it| it == label) {
                return;
            }
        }
        panic!("Tab n'atteint pas « {label} »");
    }
}

fn drafts() -> Hands {
    let mut it = Played::new();
    it.shell.view = View::Drafts;
    it.shell.drafts = (1..=3).map(|id| listed(id, "x")).collect();
    Hands::on(it)
}

/// Entrée tenue sur « Jeter » : une touche, un brouillon.
#[test]
fn a_held_key_never_throws_two_drafts() {
    let mut hands = drafts();
    hands.tab_to("Jeter");
    hands.it.take();
    let mut stored: Vec<_> = (1..=3).map(|id| listed(id, "x")).collect();
    let mut deleted = Vec::new();
    // Une touche tenue : aucune relâche, et le service répond entre deux images.
    for _ in 0..12 {
        hands.frame(vec![key(egui::Key::Enter, true)]);
        for request in hands.it.take() {
            match request {
                Request::DeleteDraft { id } => {
                    deleted.push(id);
                    stored.retain(|it| it.id != Some(id));
                    hands.it.say(Reply::DraftDeleted { id });
                }
                Request::Drafts { opening } => {
                    let found = stored.clone();
                    hands.it.say(Reply::Drafts { opening, found });
                }
                _ => {}
            }
        }
    }
    let left = hands.it.shell.drafts.len();
    assert!(
        deleted.len() <= 1 && left == 2,
        "effacés : {deleted:?}, il en reste {left}"
    );
}

fn deleted(hands: &Hands) -> Vec<i64> {
    let asked = hands.it.take().into_iter();
    asked
        .filter_map(|it| match it {
            Request::DeleteDraft { id } => Some(id),
            _ => None,
        })
        .collect()
}

/// Un brouillon jeté dans la liste revient d'un geste, et ne s'efface qu'avec la phrase.
#[test]
fn a_draft_thrown_from_the_list_comes_back_until_its_words_are_gone() {
    let ids = |hands: &Hands| -> Vec<_> {
        let mut ids: Vec<_> = hands.it.shell.drafts.iter().map(|it| it.id).collect();
        ids.sort_unstable();
        ids
    };
    for by_key in [false, true] {
        let mut hands = drafts();
        hands.click("Jeter");
        assert_eq!(ids(&hands), [Some(2), Some(3)]);
        // Le service rend encore les trois : le jeté ne reparaît pas.
        let found = (1..=3).map(|id| listed(id, "x")).collect();
        let opening = None;
        hands.it.say(Reply::Drafts { opening, found });
        hands.rest();
        assert_eq!(ids(&hands), [Some(2), Some(3)]);
        assert!(hands.shows("Brouillon jeté."));
        // Fermer maintenant laisse le brouillon : rien n'est parti.
        assert_eq!(deleted(&hands), Vec::<i64>::new());
        if by_key {
            hands.press_with(egui::Key::Z, egui::Modifiers::COMMAND);
        } else {
            hands.click("Annuler");
        }
        assert_eq!(ids(&hands), [Some(1), Some(2), Some(3)], "{by_key}");
        assert_eq!(deleted(&hands), Vec::<i64>::new(), "{by_key}");
    }
    // Sans rien faire, il s'efface, une fois.
    let mut hands = drafts();
    hands.click("Jeter");
    let long_ago = Instant::now().checked_sub(std::time::Duration::from_secs(60));
    hands.it.shell.said_at = long_ago;
    hands.rest();
    assert_eq!(deleted(&hands), [1]);
    hands.rest();
    assert_eq!(deleted(&hands), Vec::<i64>::new());
    // Un second jeté, ou une autre phrase, efface le premier.
    let mut hands = drafts();
    hands.click("Jeter");
    hands.click("Jeter");
    assert_eq!(deleted(&hands), [1]);
    hands.it.shell.say(theme::Tone::Info, "Autre chose.");
    hands.rest();
    assert_eq!(deleted(&hands), [2]);
}

/// Jeté dans la liste alors qu'il est ouvert, puis gardé : la rédaction retrouve sa ligne.
#[test]
fn an_open_draft_thrown_and_kept_is_still_the_same_draft() {
    let mut hands = drafts();
    hands.it.shell.compose = Some(written("ouvert", Some(1), 5));
    hands.it.shell.toss(1);
    let row = |hands: &Hands| hands.it.shell.compose.as_ref().unwrap().draft;
    assert_eq!(row(&hands), None);
    hands.it.shell.keep_tossed();
    assert_eq!(row(&hands), Some(1));
    assert_eq!(deleted(&hands), Vec::<i64>::new());
}

/// Ce qui ne se défait pas ne répond pas à une touche tenue depuis avant la question.
#[test]
fn a_held_key_resends_nothing() {
    let mut it = Played::new();
    it.shell.view = View::Outbox;
    let line = |id: i64| {
        serde_json::from_value(serde_json::json!({
            "id": id, "account": 1, "sender": "a@exemple.invalid",
            "recipients": ["b@exemple.invalid"], "state": "committing", "doubtful": true,
            "attempts": 1, "queued_at": 1, "last_error": null, "resendable": false,
        }))
        .unwrap()
    };
    it.shell.outbox = vec![line(1), line(2)];
    let mut hands = Hands::on(it);
    let decided = |hands: &Hands| {
        let asked = hands.it.take().into_iter();
        asked
            .filter(|it| matches!(it, Request::Decide { .. }))
            .count()
    };
    for _ in 0..6 {
        hands.rest();
    }
    let resend = "Il n'est pas arrivé — renvoyer";
    hands.tab_to(resend);
    // Tenue depuis plus tôt : egui marque les suivantes comme répétées.
    let hold = |hands: &mut Hands| hands.frame(vec![key(egui::Key::Enter, true)]);
    hands.ctx.memory_mut(|it| it.stop_text_input());
    hold(&mut hands);
    hands.tab_to(resend);
    for _ in 0..5 {
        hold(&mut hands);
    }
    assert_eq!(decided(&hands), 0, "une touche tenue a renvoyé");
    hands.frame(vec![key(egui::Key::Enter, false)]);
    // Le témoin : la même touche, frappée.
    hold(&mut hands);
    assert_eq!(decided(&hands), 1);
}

fn answering() -> Hands {
    let mut it = Played::new();
    it.shell.start_reply(false);
    let mut hands = Hands::on(it);
    hands.it.shell.compose.as_mut().unwrap().text = "D'accord.".to_owned();
    hands.rest();
    hands.it.take();
    hands
}

/// Échap ferme un menu, et rien dessous.
#[test]
fn escape_closes_the_menu_and_nothing_under_it() {
    let mut wrong = Vec::new();
    let mut hands = scene(&("message", &[], read));
    assert!(hands.it.shell.selected.is_some());
    hands.click("Plus");
    assert!(egui::Popup::is_any_open(&hands.ctx), "pas de menu");
    hands.press(egui::Key::Escape);
    assert!(!egui::Popup::is_any_open(&hands.ctx), "le menu reste");
    if hands.it.shell.selected.is_none() {
        wrong.push("message");
    }
    hands.press(egui::Key::Escape);
    assert!(hands.it.shell.selected.is_none(), "le témoin");

    let mut hands = answering();
    hands.click("Plus");
    assert!(egui::Popup::is_any_open(&hands.ctx), "pas de menu");
    hands.press(egui::Key::Escape);
    if hands.it.shell.compose.is_none() {
        wrong.push("rédaction");
    }
    assert!(wrong.is_empty(), "fermé aussi : {wrong:?}");
}

fn sends(hands: &Hands) -> bool {
    let mut asked = hands.it.take().into_iter();
    asked.any(|it| matches!(it, Request::Send(_)))
}

/// Ctrl+Entrée n’envoie pas pendant qu’une question ou un menu est à l’écran.
#[test]
fn nothing_leaves_under_a_question() {
    let mut hands = answering();
    hands.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    assert!(sends(&hands), "le témoin : sans question, il part");

    let mut wrong = Vec::new();
    let mut hands = answering();
    hands.it.shell.follow("https://a.example/", &[]);
    hands.rest();
    hands.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    if sends(&hands) {
        wrong.push("lien");
    }
    let mut hands = answering();
    hands.it.shell.pretend_closing();
    hands.rest();
    hands.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    if sends(&hands) {
        wrong.push("fermeture");
    }
    let mut hands = answering();
    hands.click("Plus");
    hands.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    if sends(&hands) {
        wrong.push("menu");
    }
    let mut hands = answering();
    super::refine_tests::searched_once(&mut hands.it.shell);
    hands.rest();
    assert!(hands.it.shell.recalled.is_open(), "le témoin : la liste");
    hands.press_with(egui::Key::Enter, egui::Modifiers::COMMAND);
    if sends(&hands) {
        wrong.push("recherches récentes");
    }
    assert!(wrong.is_empty(), "parti sous : {wrong:?}");
}

/// Un résultat se dit « Non lu » quand le service le sait, et jamais par défaut.
#[test]
fn a_result_is_unread_only_when_the_service_knows() {
    let mut hands = Hands::on(Played::new());
    let unread = |hands: &Hands| {
        let named = hands.nodes.iter().map(|it| hands.name(&it.node));
        named.filter(|it| it.starts_with("Non lu, ")).count()
    };
    super::refine_tests::labels_on(&mut hands.it.shell, false);
    hands.it.shell.results.as_mut().unwrap()[0].unread = true;
    hands.rest();
    assert_eq!(unread(&hands), 1);
    hands.it.shell.found.said.understood = None;
    hands.rest();
    assert_eq!(unread(&hands), 0, "un service ancien rend tout « non lu »");
}

/// AltGr+E écrit « € », et « ^ » puis « e » écrit « ê » : la touche E n'a pas été demandée.
#[test]
fn a_letter_acts_only_when_it_is_what_was_typed() {
    let files = |text: Option<&str>| {
        let mut hands = Hands::on(played());
        hands.it.take();
        hands.strike(egui::Key::E, text);
        let asked = hands.it.take();
        asked.iter().any(|it| matches!(it, Request::Moves(_)))
    };
    assert!(files(Some("e")), "le témoin");
    assert!(files(Some("E")), "verrouillage majuscule");
    // Un clavier sans lettres latines : la place de la touche fait foi.
    assert!(files(Some("у")), "cyrillique");
    let wrong: Vec<_> = [Some("€"), Some("ê"), Some("^e"), None]
        .into_iter()
        .filter(|it| files(*it))
        .collect();
    assert!(wrong.is_empty(), "archivé par : {wrong:?}");
}

/// Un écran d'essai, et les clics qui l'ouvrent.
type Scene = (&'static str, &'static [&'static str], fn(&mut Shell));

fn read(shell: &mut Shell) {
    let mut message = super::tests::opened(
        "a@exemple.invalid",
        Some("Claire Fontaine"),
        &[
            "moi@exemple.invalid",
            "b@exemple.invalid",
            "c@exemple.invalid",
        ],
        "Bonjour.",
    );
    message.row.id = 2;
    message.attachments = vec![dto::Attachment {
        name: Some("devis.pdf".to_owned()),
        mime: "application/pdf".to_owned(),
        size: 1_000,
        content_id: None,
    }];
    shell.parts.reset(2, &message.attachments, &[]);
    shell.thread = (2..=4).map(super::moving::tests::row).collect();
    shell.message = Some(Box::new(message));
}

fn write(shell: &mut Shell) {
    shell.close_message();
    shell.accounts.push(dto::Account {
        id: 2,
        name: "compte-b".to_owned(),
        address: Some("autre@exemple.invalid".to_owned()),
        can_send: true,
        enabled: true,
    });
    let mut draft = written("Bonjour", None, 1);
    draft.cc = "c@exemple.invalid".to_owned();
    shell.open_compose(draft);
}

fn settings(shell: &mut Shell, page: crate::settings::Page) {
    shell.settings = Some(page);
    shell.show_page(super::pages::Tab::Accounts);
}

fn filter(shell: &mut Shell, detailed: bool) {
    shell.show_page(super::pages::Tab::Filters);
    let page = shell.filters.as_mut().unwrap();
    page.account = Some(1);
    page.filters = Some(Vec::new());
    page.detailed = detailed;
    let mut form = crate::filters::Form::new(1);
    if detailed {
        form.conditions.extend(form.conditions.clone());
    }
    page.editing = Some(form);
}

const ADVANCED: &str = "Réglages avancés (TLS, port 993, mot de passe)";

const SCENES: &[Scene] = &[
    ("liste", &[], |it| it.close_message()),
    ("message", &[], read),
    ("menu Plus", &["Plus"], read),
    ("choix du dossier", &["Déplacer"], read),
    ("choisir", &[], |it| {
        it.close_message();
        it.pick(3);
        it.pick(5);
    }),
    ("écrire", &["Objet"], write),
    ("répondre", &[], |it| {
        read(it);
        it.start_reply(false);
    }),
    ("signature", &["Lien…"], |it| {
        write(it);
        it.editor = Some(crate::signature::Editor::new(1, None));
    }),
    ("brouillons", &[], |it| {
        it.close_message();
        it.view = View::Drafts;
        it.unsaved = vec![written("perdu", None, 9)];
        it.drafts = vec![listed(1, "x"), listed(2, "x")];
    }),
    ("boîte d'envoi", &[], |it| {
        it.close_message();
        it.view = View::Outbox;
        it.outbox = [(1, "queued"), (2, "committing"), (3, "failed"), (4, "sent")]
            .map(|(id, state)| {
                serde_json::from_value(serde_json::json!({
                    "id": id, "account": 1, "sender": "a@exemple.invalid",
                    "recipients": ["b@exemple.invalid"], "state": state,
                    "doubtful": state == "committing", "attempts": 1, "queued_at": 1,
                    "last_error": "Refusé.", "resendable": state == "failed",
                }))
                .unwrap()
            })
            .into();
    }),
    ("source", &[], |it| {
        read(it);
        it.open_source(crate::worker::SourceOf::Message(2), "Le sujet".to_owned());
        it.source.as_mut().unwrap().found = Some(dto::MessageSource {
            headers: "Subject: Le sujet".to_owned(),
            body: "Bonjour.".to_owned(),
            total: 42,
            headers_truncated: false,
            body_truncated: false,
            invalid_sequences: 0,
            escaped_controls: 0,
        });
    }),
    ("aperçu d'un texte", &[], |it| {
        read(it);
        let notes = dto::Attachment {
            name: Some("notes.txt".to_owned()),
            mime: "text/plain".to_owned(),
            size: 9,
            content_id: None,
        };
        it.parts.reset(2, &[notes], &[]);
        it.parts.open(0);
        it.parts
            .arrived(2, 0, crate::parts::tests::a_text("notes.txt"));
    }),
    ("recherche", &[], |it| {
        it.close_message();
        it.query = "devis".to_owned();
        it.results = Some(it.rows.clone());
    }),
    ("une phrase en bas", &[], |it| {
        it.close_message();
        it.say(theme::Tone::Attention, "Une phrase.");
    }),
    ("général", &[], |it| {
        it.show_page(super::pages::Tab::General)
    }),
    ("clavier", &[], |it| {
        it.show_page(super::pages::Tab::Keyboard)
    }),
    ("entretien", &[], |it| {
        it.show_page(super::pages::Tab::Upkeep)
    }),
    ("comptes", &[], |it| {
        settings(it, crate::settings::Page::default())
    }),
    ("compte, adresse", &["＋ Ajouter un compte…"], |it| {
        settings(it, crate::settings::Page::default());
    }),
    ("compte, serveur", &[ADVANCED], |it| {
        let page = crate::settings::Page {
            declaring: Some(crate::settings::AccountForm::new()),
            ..crate::settings::Page::default()
        };
        settings(it, page);
    }),
    ("compte, envoi", &[], |it| {
        let page = crate::settings::Page {
            submitting: Some(crate::settings::SubmissionForm::default()),
            ..crate::settings::Page::default()
        };
        settings(it, page);
    }),
    ("compte, navigateur", &["Réglages avancés"], |it| {
        let page = crate::settings::Page {
            consenting: Some(crate::settings::ConsentForm::default()),
            consent_url: Some("https://a.invalid/".to_owned()),
            ..crate::settings::Page::default()
        };
        settings(it, page);
    }),
    ("filtre", &[], |it| filter(it, false)),
    ("filtre, tous les réglages", &[], |it| filter(it, true)),
    ("lien", &[], |it| {
        read(it);
        it.follow("https://a.invalid/", &[]);
    }),
    ("fermer", &[], |it| {
        read(it);
        it.parts.pretend_saving(7, &["devis.pdf"]);
        it.pretend_closing();
    }),
];

fn scene((name, path, set): &Scene) -> Hands {
    let mut it = played();
    it.shell.message = None;
    set(&mut it.shell);
    let mut hands = Hands::on(it);
    for label in *path {
        hands.click(label);
    }
    assert!(hands.nodes.len() > 5, "{name} : écran vide");
    hands
}

impl Hands {
    /// Ce qui se saisit ou se clique, et n'a pas de nom qu'on puisse dire.
    fn unnamed(&self) -> Vec<String> {
        use accesskit::{Action, Role};
        // À egui. Les bords des volets, mis dans l'ordre de Tab sans nom ni geste au clavier ; et la barre
        // de titre qu'il dessine ici pour la source, que le système dessine dans l'application.
        let source = egui::Id::new(egui::ViewportId::from_hash_of("mailcore-source"));
        let edges = [
            egui::Id::new("dossiers").with("__resize"),
            egui::Id::new("liste").with("__resize"),
            source.with("__title_click"),
        ]
        .map(|it| it.accesskit_id());
        self.nodes
            .iter()
            .filter(|it| !edges.contains(&it.id))
            .filter(|it| {
                let field = matches!(
                    it.node.role(),
                    Role::TextInput
                        | Role::MultilineTextInput
                        | Role::PasswordInput
                        | Role::SearchInput
                        | Role::ComboBox
                );
                // Un texte se laisse sélectionner, donc cliquer : une date y suffit.
                let text = it.node.role() == Role::Label && it.node.value().is_some();
                // Le cadre d'un menu prend les clics perdus ; ce sont ses entrées qui répondent.
                let frame = it.node.role() == Role::Unknown && !it.node.children().is_empty();
                field || (!text && !frame && it.node.supports_action(Action::Click))
            })
            .filter(|it| !self.name(&it.node).chars().any(char::is_alphabetic))
            .map(|it| {
                let (role, value) = (it.node.role(), it.node.value());
                format!(
                    "{role:?} {:?} {value:?} {:?}",
                    self.name(&it.node),
                    it.node.bounds()
                )
            })
            .collect()
    }
}

/// Aucun champ, aucun bouton n'arrive sans nom à un lecteur d'écran, sur aucun écran.
#[test]
fn everything_that_answers_has_a_name() {
    let mut wrong = Vec::new();
    let mut fields = 0;
    let mut seen = std::collections::BTreeSet::new();
    for it in SCENES {
        let hands = scene(it);
        let is_field = |it: &&Node| it.node.role() == accesskit::Role::TextInput;
        fields += hands.nodes.iter().filter(is_field).count();
        seen.extend(hands.nodes.iter().map(|it| hands.name(&it.node)));
        wrong.extend(
            hands
                .unnamed()
                .into_iter()
                .map(|what| format!("{} : {what}", it.0)),
        );
    }
    assert!(wrong.is_empty(), "sans nom :\n{}", wrong.join("\n"));
    // Un contrôle qui ne voit aucun champ ne prouve rien.
    assert!(fields > 30, "{fields} champs vus");
    // Chaque écran a montré ce qu'il annonce.
    for name in [
        "Texte de la pièce jointe",
        "Source du message",
        "Mot de passe",
        "Signature",
        "Annuler l'envoi",
        "Chercher un dossier",
        "Valeur de la condition 2",
        "Copie cachée",
    ] {
        assert!(seen.contains(name), "« {name} » n'est sur aucun écran");
    }
}

/// Le contrôle du contrôle : un champ comme egui le laisse, et une image qui se clique.
#[test]
fn the_check_sees_a_field_without_a_name() {
    let mut hands = Hands::on(played());
    let mut look = |draw: &mut dyn FnMut(&mut egui::Ui)| {
        let mut output = hands.ctx.run_ui(egui::RawInput::default(), |ui| draw(ui));
        let update = output.platform_output.accesskit_update.take().unwrap();
        let nodes = update.nodes.into_iter();
        hands.nodes = nodes.map(|(id, node)| Node { id, node }).collect();
        output.drop_without_applying_deltas();
        hands.unnamed().len()
    };
    let mut text = String::new();
    let mut bare = |ui: &mut egui::Ui| {
        ui.label("Nom");
        ui.add(egui::TextEdit::singleline(&mut text).hint_text("exemple"));
        let _ = ui.allocate_exact_size(egui::vec2(9.0, 9.0), egui::Sense::click());
        let _ = ui.button("×");
    };
    assert_eq!(look(&mut bare), 3);
}

impl Hands {
    /// Ce qui se dit tout seul, et si cela coupe la parole.
    fn aloud(&self) -> Vec<(String, bool)> {
        self.nodes
            .iter()
            .filter_map(|it| {
                let live = it.node.live()?;
                let said = it.node.value()?.to_owned();
                Some((said, live == accesskit::Live::Assertive))
            })
            .collect()
    }
}

/// La phrase du bas se dit sans qu'on la cherche ; un échec coupe la parole.
#[test]
fn what_happens_is_said_aloud() {
    let mut hands = Hands::on(played());
    assert!(hands.aloud().is_empty(), "le témoin");
    for (tone, urgent) in [(theme::Tone::Done, false), (theme::Tone::Failed, true)] {
        hands.it.shell.say(tone, "Une phrase.");
        hands.rest();
        assert_eq!(hands.aloud(), [("Une phrase.".to_owned(), urgent)]);
    }
    // Un compte à rebours se dit une fois, pas à chaque seconde.
    for left in [9, 8, 7] {
        let said = format!("Il partira dans {left} s.");
        hands.it.shell.say(theme::Tone::Done, said);
        hands.rest();
        assert_eq!(hands.aloud()[0].0, "Il partira dans 9 s.");
    }
}

/// Une question ou un menu refermé rend le focus à ce qui l'avait ouvert.
#[test]
fn the_focus_comes_back_after_a_menu_and_a_question() {
    // Un menu ouvert au clavier.
    let mut hands = scene(&("menu", &[], read));
    hands.tab_to("Plus de gestes");
    hands.press(egui::Key::Enter);
    assert!(egui::Popup::is_any_open(&hands.ctx), "pas de menu");
    hands.press(egui::Key::Escape);
    assert_eq!(hands.focused().as_deref(), Some("Plus de gestes"));
    // Ouvert à la souris, personne n'avait le focus : il ne tombe nulle part.
    // Même quand on écrivait juste avant : le curseur rendu mangerait le raccourci suivant.
    for writing in [false, true] {
        let mut hands = scene(&("menu", &[], read));
        if writing {
            hands.press(egui::Key::Slash);
            assert_eq!(hands.focused().as_deref(), Some("Rechercher"));
        }
        hands.click("Plus");
        assert!(egui::Popup::is_any_open(&hands.ctx), "pas de menu");
        hands.press(egui::Key::Escape);
        assert_eq!(hands.ctx.memory(egui::Memory::focused), None, "{writing}");
    }
    // Une question, fermée par Échap ou par son bouton, qui a le focus dès qu'elle s'ouvre.
    for by in [egui::Key::Escape, egui::Key::Enter] {
        for closing in [false, true] {
            let mut hands = scene(&("question", &[], read));
            hands.tab_to("Plus de gestes");
            if closing {
                hands.it.shell.pretend_closing();
            } else {
                hands.it.shell.follow("https://a.invalid/", &[]);
            }
            hands.rest();
            let stay = if closing { "Ne pas fermer" } else { "Annuler" };
            assert_eq!(hands.focused().as_deref(), Some(stay), "{closing}");
            hands.press(by);
            assert!(!hands.it.shell.is_covered(), "{by:?} {closing}");
            assert_eq!(
                hands.focused().as_deref(),
                Some("Plus de gestes"),
                "{by:?} {closing}"
            );
        }
    }
}

/// Le formulaire qu'on ouvre attend la frappe, et ne reprend pas le curseur qu'on a déplacé.
#[test]
fn a_form_waits_for_the_first_letter() {
    let mut hands = scene(&("compte", &[], |it| {
        settings(it, crate::settings::Page::default());
    }));
    hands.click("＋ Ajouter un compte…");
    assert_eq!(hands.focused().as_deref(), Some("Adresse e-mail"));
    hands.press(egui::Key::Tab);
    hands.rest();
    assert_ne!(hands.focused().as_deref(), Some("Adresse e-mail"));
}

/// Un lien d'un message en texte s'atteint avec Tab, et ne s'ouvre qu'après la question.
#[test]
fn a_link_in_a_text_opens_without_a_mouse() {
    let linked = |shell: &mut Shell| {
        read(shell);
        shell.body = mailhtml::blocks::blocks(
            "<p>Voir <a href=\"https://a.invalid/\">le <b>devis</b></a> ou \
             <a href=\"https://b.invalid/\">la suite</a></p>",
        );
    };
    let mut hands = scene(&("texte", &[], linked));
    hands.tab_to("le devis, lien vers a.invalid");
    let hold = |hands: &mut Hands| hands.frame(vec![key(egui::Key::Enter, true)]);
    hands.tab_to("la suite, lien vers b.invalid");
    assert!(hands.it.shell.following.is_none());
    hold(&mut hands);
    hands.rest();
    assert!(hands.it.shell.following.is_some());
    assert!(hands.shows("Annuler"));
}

/// La ligne d'un échange qui a le focus se voit : un cadre de l'accent, pas seulement un fond.
#[test]
fn the_focused_line_of_a_thread_can_be_seen() {
    let mut hands = scene(&("échange", &[], read));
    let accent = theme::accent(&hands.ctx);
    let framed = |hands: &Hands| {
        let thick = |it: &&(egui::Rect, egui::Stroke)| {
            it.1.width >= 2.0 && it.1.color == accent && it.0.width() > 200.0
        };
        hands.edges.iter().filter(thick).count()
    };
    assert_eq!(framed(&hands), 0, "le témoin");
    for _ in 0..80 {
        hands.press(egui::Key::Tab);
        if hands.focused().is_some_and(|it| it.starts_with("Ouvrir ")) {
            assert_eq!(framed(&hands), 1);
            return;
        }
    }
    panic!("aucune ligne d'échange");
}

/// Le carnet, sans souris : ↓ choisit, Entrée écrit, et la frappe continue à la suite.
#[test]
fn an_address_is_chosen_with_the_arrows() {
    let open = || {
        let mut hands = scene(&("écrire", &[], |it| {
            it.close_message();
            it.start_compose();
        }));
        hands.it.take();
        hands.frame(vec![egui::Event::Text("cl".to_owned())]);
        hands.rest();
        let asked = hands.it.take().into_iter();
        let mut tokens = asked.filter_map(|it| match it {
            Request::Complete { token, .. } => Some(token),
            _ => None,
        });
        let token = tokens.next_back().unwrap();
        let found = ["Claire", "Clément"].map(|name| {
            serde_json::from_value(serde_json::json!({
                "name": name, "address": format!("{}@exemple.invalid", name.len()),
                "label": name, "seen_to": 1, "seen_from": 1, "score": 1,
            }))
            .unwrap()
        });
        let found = found.into();
        hands.it.say(Reply::Complete { token, found });
        hands.rest();
        assert!(hands.shows("Clément"));
        hands
    };
    let to = |hands: &Hands| hands.it.shell.compose.as_ref().unwrap().to.clone();
    let mut hands = open();
    hands.press(egui::Key::ArrowDown);
    hands.press(egui::Key::ArrowDown);
    assert!(hands.aloud().iter().any(|it| it.0 == "Clément"));
    hands.press(egui::Key::Enter);
    assert_eq!(to(&hands), "Clément <8@exemple.invalid>, ");
    assert!(!hands.shows("Claire"), "la liste reste");
    hands.frame(vec![egui::Event::Text("marc".to_owned())]);
    assert_eq!(to(&hands), "Clément <8@exemple.invalid>, marc");

    // Échap ferme la liste et laisse le curseur ; un second quitte la rédaction, comme avant.
    let mut hands = open();
    hands.press(egui::Key::Escape);
    assert!(!hands.shows("Claire") && hands.it.shell.compose.is_some());
    hands.frame(vec![egui::Event::Text("a".to_owned())]);
    assert_eq!(to(&hands), "cla");
    // Sans rien choisir, Entrée n'écrit personne.
    let mut hands = open();
    hands.press(egui::Key::Enter);
    assert_eq!(to(&hands), "cl");
}

/// Oublier un compte, retirer un filtre, abandonner une saisie : la question se lit avant de répondre.
#[test]
fn what_cannot_be_undone_waits_to_be_read() {
    let account = |it: &mut Shell| {
        let page = crate::settings::Page {
            accounts: vec![crate::settings::AccountDetail {
                id: 1,
                name: "a@exemple.invalid".to_owned(),
                server: "imap.exemple.invalid:993".to_owned(),
                username: "a@exemple.invalid".to_owned(),
                security: "tls".to_owned(),
                auth: "password".to_owned(),
                secret: true,
                submission: None,
                enabled: true,
            }],
            forgetting: Some(1),
            ..crate::settings::Page::default()
        };
        settings(it, page);
    };
    let listed = |it: &mut Shell| {
        filter(it, false);
        let page = it.filters.as_mut().unwrap();
        page.editing = None;
        page.deleting = Some(7);
        let known = serde_json::json!({
            "id": 7, "account": 1, "name": "lettres", "position": 1, "enabled": true,
            "match_all": true, "conditions": [
                {"field": "from", "operator": "is", "value": "a@exemple.invalid"},
            ],
            "target": 8, "moved": 0, "refused": 0, "server_refused": 0,
            "server_last_refusal": null,
        });
        page.filters = Some(vec![serde_json::from_value(known).unwrap()]);
    };
    let typed = |it: &mut Shell| {
        filter(it, true);
        let page = it.filters.as_mut().unwrap();
        page.editing.as_mut().unwrap().name = "lettres".to_owned();
        it.leave_page();
    };
    type Ask = (&'static str, fn(&mut Shell), fn(&Shell) -> bool);
    let asks: [Ask; 3] = [
        ("Oui, oublier", account, |it| {
            it.settings.as_ref().unwrap().forgetting.is_some()
        }),
        ("Retirer", listed, |it| {
            it.filters.as_ref().unwrap().deleting.is_some()
        }),
        ("Abandonner", typed, |it| it.pages.is_open()),
    ];
    for (label, set, waits) in asks {
        let mut hands = scene(&(label, &[], set));
        assert!(waits(&hands.it.shell), "{label}");
        let at = place(&hands.texts, label);
        hands.frame(click(at));
        hands.rest();
        assert!(waits(&hands.it.shell), "{label} : parti avant d'être lu");
        hands.rest();
        hands.click(label);
        assert!(!waits(&hands.it.shell), "{label} : le témoin");
    }
}
