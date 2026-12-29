//! Ce que la recherche a compris, en étiquettes, et « Préciser ».
//!
//! **Une étiquette ne dit que ce que la réponse redit** ([`Applied`]), jamais ce que l'écran a demandé.
//! Comprise dans le texte, elle classe : ces messages passent devant, les autres restent plus bas.
//! Choisie à la main, elle filtre. Une lecture douteuse — « rue Paul Bert » prise pour quelqu'un — se
//! montre comme telle, et se retire d'un clic : ses mots se cherchent alors à la lettre.

use mailapi::sender::shown;
use mailapi::souvenir::{
    Applied, Chosen, ChosenPerson, KindName, Params, Person, PieceName, RoleName, Source, zone_here,
};

use super::seeking::SHOW_BIN;
use super::{Shell, dates, elide};
use crate::spoken::Spoken as _;
use crate::theme;

/// Combien de personnes et d'années se proposent.
const PEOPLE: usize = 8;
const YEARS: i16 = 6;
/// Ce qu'une étiquette montre de son texte.
const LABEL: usize = 48;
/// La hauteur de la liste des dossiers.
const FOLDERS: f32 = 320.0;
const TOO_OLD: &str = "Le service mailcore doit être mis à jour pour préciser une recherche.";

/// Ce que l'utilisateur a choisi à la main. Il reste quand les mots changent.
#[derive(Debug, Default)]
pub(super) struct Refining {
    chosen: Option<Chosen>,
    /// Les genres rendus à la lettre, pour ce texte-là.
    literal: Vec<KindName>,
    /// Ce que montre le menu ouvert ; `None` : les quatre genres.
    page: Option<KindName>,
    /// Une étiquette retirée au clavier : le focus attend « Préciser ».
    refocus: bool,
    /// Une étiquette a le focus.
    #[cfg(test)]
    on_a_label: bool,
}

/// Un choix dans un menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Choice {
    Page(KindName),
    Person(ChosenPerson),
    /// Le premier jour, et le lendemain du dernier.
    Period(Option<String>, Option<String>),
    Piece(PieceName),
    Folder(i64),
    /// Ce genre-là se cherche à la lettre.
    Literal(KindName),
}

/// De quoi remplir un menu.
#[derive(Debug, Default)]
struct Facts {
    /// Le nom et l'adresse de ceux qui ont écrit les messages trouvés.
    people: Vec<(String, String)>,
    folders: Vec<(i64, String)>,
    year: i16,
}

/// Rien de choisi.
fn anything() -> Chosen {
    Chosen {
        bin: SHOW_BIN,
        ..Chosen::default()
    }
}

impl Refining {
    fn is_chosen(&self) -> bool {
        self.chosen.as_ref().is_some_and(|it| *it != anything())
    }

    fn drop_kind(&mut self, kind: KindName) {
        let chosen = self.chosen.get_or_insert_with(anything);
        match kind {
            KindName::Person => chosen.person = None,
            KindName::Period => (chosen.since, chosen.until) = (None, None),
            KindName::Attachment => chosen.attachment = None,
            KindName::Folder => chosen.folder = None,
            // Il n'y a pas de choix à la main pour elle.
            KindName::Direction => {}
        }
    }

    fn choose(&mut self, choice: &Choice) {
        let chosen = self.chosen.get_or_insert_with(anything);
        match choice {
            Choice::Person(it) => chosen.person = Some(it.clone()),
            Choice::Period(since, until) => {
                (chosen.since, chosen.until) = (since.clone(), until.clone());
            }
            Choice::Piece(it) => chosen.attachment = Some(*it),
            Choice::Folder(it) => chosen.folder = Some(*it),
            Choice::Page(_) | Choice::Literal(_) => {}
        }
    }

    #[cfg(test)]
    pub(super) const fn on_a_label(&self) -> bool {
        self.on_a_label
    }

    /// Reprend les choix d'une recherche d'avant.
    pub(super) fn recall(&mut self, asked: Params) {
        self.chosen = asked.filters;
        self.literal = asked.as_words;
    }

    pub(super) fn forget(&mut self) {
        *self = Self::default();
    }

    /// Un autre texte : ce qu'on avait rendu à la lettre était de l'ancien.
    pub(super) fn other_text(&mut self) {
        self.literal.clear();
    }
}

impl Choice {
    /// Le genre que ce choix remplace.
    const fn kind(&self) -> Option<KindName> {
        match self {
            Self::Person(_) => Some(KindName::Person),
            Self::Period(..) => Some(KindName::Period),
            Self::Piece(_) => Some(KindName::Attachment),
            Self::Folder(_) => Some(KindName::Folder),
            Self::Page(_) | Self::Literal(_) => None,
        }
    }
}

/// Le nom de quelqu'un, ou son adresse quand le nom prétend en être une autre.
fn named(it: &Person) -> &str {
    shown(it.name.as_deref(), &it.address)
}

/// Ce qu'une étiquette dit. Un doute s'y lit : au survol seulement, personne ne le verrait.
pub(super) fn label(it: &Applied) -> String {
    let text = match it.kind {
        KindName::Person => {
            let side = match it.role {
                Some(RoleName::From) => "De",
                Some(RoleName::To) => "À",
                _ => "Avec",
            };
            let mut names: Vec<String> = Vec::new();
            for name in it.people.iter().map(named) {
                if !names.iter().any(|it| it == name) {
                    names.push(name.to_owned());
                }
            }
            let others = names.len().saturating_sub(2) + it.more;
            names.truncate(2);
            // Personne de ce nom dans le carnet : c'est le texte qui le dit.
            let mut said = names.join(" ou ");
            if said.is_empty() {
                said = it.text.clone().unwrap_or_default();
            }
            match others {
                0 => format!("{side} : {said}"),
                1 => format!("{side} : {said} ou 1 autre"),
                n => format!("{side} : {said} ou {n} autres"),
            }
        }
        KindName::Period => dates::period(it.since.as_deref(), it.until.as_deref()),
        KindName::Attachment => match it.piece {
            Some(PieceName::Pdf) => "PDF joint",
            Some(PieceName::Image) => "Image jointe",
            Some(PieceName::Sheet) => "Tableur joint",
            Some(PieceName::Document) => "Document joint",
            Some(PieceName::Any) | None => "Pièce jointe",
        }
        .to_owned(),
        KindName::Direction if it.sent == Some(true) => "Envoyés".to_owned(),
        KindName::Direction => "Reçus".to_owned(),
        KindName::Folder => {
            let names: Vec<&str> = it.folders.iter().map(|it| crate::side::leaf(it)).collect();
            format!("Dossier : {}", names.join(" ou "))
        }
    };
    if is_doubtful(it) {
        format!("{text}, peut-être")
    } else {
        text
    }
}

/// Lu dans un mot ordinaire, ou une pièce dont le type n'est pas rangé.
fn is_doubtful(it: &Applied) -> bool {
    !it.clear || it.exact == Some(false)
}

/// Ce que l'étiquette fait à la liste.
fn explained(it: &Applied) -> String {
    let typed = it.text.as_deref().unwrap_or_default();
    if it.source == Source::Filter {
        if it.exact == Some(false) {
            return "Choisi par vous. Le type des pièces n'est pas toujours connu : d'autres \
                    pièces peuvent s'y mêler."
                .to_owned();
        }
        return "Choisi par vous : la liste ne garde que ces messages.".to_owned();
    }
    if it.clear {
        format!("Compris dans « {typed} » : ces messages passent devant, les autres suivent.")
    } else {
        format!(
            "« {typed} » n'est peut-être qu'un mot. Retirez l'étiquette pour le chercher tel quel."
        )
    }
}

/// Les années à proposer, les plus récentes d'abord, puis tout ce qui précède. La fin est exclue.
fn years(this: i16) -> Vec<(String, Choice)> {
    let first = |year: i16| Some(format!("{year:04}-01-01"));
    let oldest = this - YEARS + 1;
    let mut out: Vec<(String, Choice)> = (oldest..=this)
        .rev()
        .map(|year| {
            let choice = Choice::Period(first(year), first(year + 1));
            (year.to_string(), choice)
        })
        .collect();
    out.push((
        format!("Avant {oldest}"),
        Choice::Period(None, first(oldest)),
    ));
    out
}

/// Une entrée, et ce qu'elle choisit.
fn entry(ui: &mut egui::Ui, text: &str, aside: &str, chosen: &mut Option<Choice>, it: Choice) {
    let aside = egui::RichText::new(aside).small().weak();
    let button = egui::Button::new(text).shortcut_text(aside).truncate();
    if ui.add(button).clicked() {
        *chosen = Some(it);
    }
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.add_space(8.0);
        ui.label(egui::RichText::new(text).small().weak());
    });
}

/// Le contenu d'un menu : les quatre genres, ou un seul.
fn choices(ui: &mut egui::Ui, kind: Option<KindName>, facts: &Facts) -> Option<Choice> {
    let mut chosen = None;
    match kind {
        None => {
            for (text, kind) in [
                ("Une personne", KindName::Person),
                ("Une période", KindName::Period),
                ("Une pièce jointe", KindName::Attachment),
                ("Un dossier", KindName::Folder),
            ] {
                let button = egui::Button::new(text).right_text("›");
                if ui.add(button).clicked() {
                    chosen = Some(Choice::Page(kind));
                }
            }
        }
        Some(KindName::Person) => {
            title(ui, "Écrits par");
            if facts.people.is_empty() {
                ui.weak("Personne d'autre dans cette liste.");
            }
            for (name, address) in &facts.people {
                let it = ChosenPerson {
                    message: None,
                    address: Some(address.clone()),
                    role: RoleName::From,
                };
                let aside = if name == address {
                    ""
                } else {
                    address.as_str()
                };
                entry(ui, name, aside, &mut chosen, Choice::Person(it));
            }
        }
        Some(KindName::Period) => {
            title(ui, "Année");
            for (text, it) in years(facts.year) {
                entry(ui, &text, "", &mut chosen, it);
            }
        }
        Some(KindName::Attachment) => {
            for (text, piece) in [
                ("Avec une pièce jointe", PieceName::Any),
                ("Avec un PDF", PieceName::Pdf),
                ("Avec une image", PieceName::Image),
                ("Avec un tableur", PieceName::Sheet),
            ] {
                entry(ui, text, "", &mut chosen, Choice::Piece(piece));
            }
        }
        Some(KindName::Folder) => {
            title(ui, "Dans le dossier");
            egui::ScrollArea::vertical()
                .max_height(FOLDERS)
                // Le menu vient de montrer une page plus courte, et en garderait la hauteur.
                .min_scrolled_height(FOLDERS)
                .show(ui, |ui| {
                    for (id, name) in &facts.folders {
                        entry(ui, name, "", &mut chosen, Choice::Folder(*id));
                    }
                });
        }
        Some(KindName::Direction) => {}
    }
    chosen
}

/// Le menu d'une étiquette : de quel côté, lequel des homonymes, le mot à la lettre, puis le reste.
fn changes(ui: &mut egui::Ui, it: &Applied, facts: &Facts) -> Option<Choice> {
    let mut chosen = None;
    if it.kind == KindName::Person {
        let person = |address: &str, role| {
            Choice::Person(ChosenPerson {
                message: None,
                address: Some(address.to_owned()),
                role,
            })
        };
        if let ([one], 0) = (it.people.as_slice(), it.more) {
            for (text, role) in [
                ("Écrits par cette personne", RoleName::From),
                ("Écrits à cette personne", RoleName::To),
                ("Échangés avec cette personne", RoleName::With),
            ] {
                if it.role != Some(role) {
                    entry(ui, text, "", &mut chosen, person(&one.address, role));
                }
            }
        } else {
            for one in it.people.iter().take(PEOPLE) {
                let role = it.role.unwrap_or_default();
                let text = format!("Seulement {}", named(one));
                let choice = person(&one.address, role);
                entry(ui, &text, &one.address, &mut chosen, choice);
            }
        }
    }
    if let (Source::Query, Some(typed)) = (it.source, &it.text) {
        let text = format!("Chercher « {typed} » tel quel");
        entry(ui, &text, "", &mut chosen, Choice::Literal(it.kind));
    }
    if it.kind != KindName::Direction {
        ui.separator();
        chosen = choices(ui, Some(it.kind), facts).or(chosen);
    }
    chosen
}

/// Le texte sans ces morceaux, dont les places sont en octets.
fn without(query: &str, mut spans: Vec<(usize, usize)>) -> String {
    spans.sort_unstable();
    let mut out = String::new();
    let mut at = 0;
    for (start, end) in spans {
        // Une place qui ne tombe pas entre deux lettres ne coupe rien.
        let Some(kept) = query.get(at..start.max(at)) else {
            return query.to_owned();
        };
        out.push_str(kept);
        out.push(' ');
        at = end.max(at);
    }
    out.push_str(query.get(at..).unwrap_or_default());
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Shell {
    /// Ce service comprend une demande, et sait la filtrer et la poursuivre.
    pub(super) fn understands(&self) -> bool {
        ["interpret", "filters", "pages"]
            .iter()
            .all(|it| self.can(it))
    }

    /// Ajoute à une demande ce qui a été choisi, si le service sait en tenir compte.
    pub(super) fn refine(&self, asked: &mut Params) {
        if !self.understands() {
            return;
        }
        asked.interpret = true;
        asked.zone = zone_here();
        asked.as_words.clone_from(&self.refining.literal);
        let chosen = self.refining.chosen.clone().unwrap_or_else(anything);
        asked.filters = (!SHOW_BIN || self.refining.is_chosen()).then_some(chosen);
    }

    /// Quelque chose est choisi, et une recherche sans mots a un sens.
    pub(super) fn has_choices(&self) -> bool {
        self.understands() && self.refining.is_chosen()
    }

    /// Le service n'a pas tenu compte d'un choix, ou ne le saura pas : il s'en va, et ça se dit.
    pub(super) fn give_up_choices(&mut self) {
        if self.refining.is_chosen() {
            self.refining.forget();
            self.say(theme::Tone::Attention, TOO_OLD);
        }
    }

    /// Ce qui a été compris et choisi, au-dessus de la liste, et « Préciser ».
    pub(super) fn labels_line(&mut self, ui: &mut egui::Ui) {
        if self.results.is_none() || self.search_broken {
            return;
        }
        let Some(understood) = &self.found.said.understood else {
            return;
        };
        let applied = understood.applied.clone();
        let mut chosen = None;
        let mut removed = None;
        #[cfg(test)]
        {
            self.refining.on_a_label = false;
        }
        let frame = egui::Frame::NONE.inner_margin(egui::Margin {
            left: 28,
            right: 12,
            top: 8,
            bottom: 0,
        });
        frame.show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                for (rank, it) in applied.iter().enumerate() {
                    let (choice, gone, by_key) = ui
                        .push_id(("étiquette", rank), |ui| self.one_label(ui, it))
                        .inner;
                    chosen = chosen.take().or(choice.map(|choice| (choice, true)));
                    if gone {
                        removed = Some(it.clone());
                        self.refining.refocus = by_key;
                    }
                }
                let button = super::column::drop_button(ui, "Préciser", "Préciser la recherche");
                let button =
                    button.on_hover_text("Une personne, une période, une pièce, un dossier");
                if button.clicked() {
                    self.refining.page = None;
                }
                if self.searching.is_none() && std::mem::take(&mut self.refining.refocus) {
                    button.request_focus();
                }
                let choice = self.menu_under(&button, None);
                chosen = chosen.take().or(choice.map(|choice| (choice, false)));
            });
        });
        if let Some(it) = removed {
            self.remove_label(&it);
        } else if let Some((choice, accepted)) = chosen {
            self.choose(&choice, accepted);
        }
    }

    /// Une étiquette : ce qu'elle a fait choisir, si on la retire, et si c'est du clavier.
    fn one_label(&mut self, ui: &mut egui::Ui, it: &Applied) -> (Option<Choice>, bool, bool) {
        let whole = label(it);
        let shown = elide(&whole, LABEL);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let button = super::column::drop_button(ui, shown, &whole);
            let button = button.on_hover_text(format!("{whole}\n{}", explained(it)));
            let away = format!("Retirer « {whole} »");
            let cross = ui
                .add(egui::Button::new("×").min_size(egui::vec2(24.0, super::panes::CONTROL)))
                .named(&away);
            let hint = match (it.source, &it.text) {
                (Source::Query, Some(typed)) => format!("{away} et chercher « {typed} » tel quel"),
                _ => away,
            };
            let cross = cross.on_hover_text(hint);
            // Prise ici : la même touche, lue par la liste, mettrait un message à la corbeille.
            let focused = button.has_focus() || cross.has_focus();
            #[cfg(test)]
            {
                self.refining.on_a_label |= focused;
            }
            let key = focused
                && ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Delete));
            let by_key = key || (cross.has_focus() && cross.clicked());
            (
                self.menu_under(&button, Some(it)),
                key || cross.clicked(),
                by_key,
            )
        })
        .inner
    }

    /// Le menu d'un de ces boutons. Un choix le ferme ; ouvrir une page l'y laisse.
    fn menu_under(&mut self, button: &egui::Response, of: Option<&Applied>) -> Option<Choice> {
        let id = egui::Popup::default_response_id(button);
        let facts = if egui::Popup::is_id_open(&button.ctx, id) {
            self.facts()
        } else {
            Facts::default()
        };
        let page = self.refining.page;
        let shown = theme::menu(button)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_width(300.0);
                ui.spacing_mut().interact_size.y = super::panes::CONTROL;
                let choice = match of {
                    Some(it) => changes(ui, it, &facts),
                    None => choices(ui, page, &facts),
                };
                if !matches!(choice, None | Some(Choice::Page(_))) {
                    ui.close();
                }
                choice
            });
        match shown.and_then(|it| it.inner) {
            Some(Choice::Page(kind)) => {
                self.refining.page = Some(kind);
                None
            }
            choice => choice,
        }
    }

    fn facts(&self) -> Facts {
        let mut people: Vec<(String, String, usize)> = Vec::new();
        for row in self.results.iter().flatten() {
            if !row.from.contains('@') || self.names.own(&row.from).is_some() {
                continue;
            }
            let same = |it: &&mut (String, String, usize)| it.1.eq_ignore_ascii_case(&row.from);
            match people.iter_mut().find(same) {
                Some(it) => it.2 += 1,
                None => people.push((row.sender().to_owned(), row.from.clone(), 1)),
            }
        }
        people.sort_by_key(|it| std::cmp::Reverse(it.2));
        people.truncate(PEOPLE);
        let several = self.names.several();
        let folders = self.folders.iter().map(|it| {
            let name = crate::side::full_name(it, &self.folders);
            let account = self.names.short(it.account_id, &it.account);
            let name = if several {
                format!("{account}, {name}")
            } else {
                name
            };
            (it.id, name)
        });
        Facts {
            people: people.into_iter().map(|it| (it.0, it.1)).collect(),
            folders: folders.collect(),
            year: dates::this_year(),
        }
    }

    /// Retire une étiquette : comprise, ses mots se cherchent à la lettre ; choisie, elle s'en va.
    pub(super) fn remove_label(&mut self, it: &Applied) {
        match it.source {
            Source::Filter => self.refining.drop_kind(it.kind),
            Source::Query => {
                if !self.refining.literal.contains(&it.kind) {
                    self.refining.literal.push(it.kind);
                }
            }
        }
        self.ask_again();
    }

    /// Un choix dans un menu. `accepted` : dans celui d'une étiquette, dont le texte est donc bien lu.
    ///
    /// Le morceau de texte qu'il remplace quitte le champ : resté, « 2023 » se chercherait comme un mot
    /// dans les messages de 2022.
    pub(super) fn choose(&mut self, choice: &Choice, accepted: bool) {
        if let Choice::Literal(kind) = choice {
            if !self.refining.literal.contains(kind) {
                self.refining.literal.push(*kind);
            }
            self.ask_again();
            return;
        }
        let Some(kind) = choice.kind() else {
            return;
        };
        self.refining.choose(choice);
        let said = &self.found.said;
        let applied = said.understood.iter().flat_map(|it| &it.applied);
        let replaced: Vec<(usize, usize)> = applied
            .filter(|it| it.kind == kind && it.source == Source::Query && (accepted || it.clear))
            .filter_map(|it| it.span)
            .collect();
        if !replaced.is_empty() {
            self.searched = without(&said.asked.query, replaced);
            self.query.clone_from(&self.searched);
            self.refining.literal.retain(|it| *it != kind);
        }
        self.ask_again();
    }

    /// La recherche n'a pas abouti : ce qui est choisi redevient ce que la liste montre. Resté, un choix
    /// qu'aucune étiquette ne dit filtrerait la recherche suivante.
    pub(super) fn choices_refused(&mut self) {
        if self.results.is_none() {
            self.refining.forget();
            return;
        }
        let shown = self.found.said.asked.clone();
        // Le champ que le choix avait réécrit, et pas celui où l'on a tapé autre chose.
        if self.query == self.searched {
            self.query.clone_from(&shown.query);
        }
        self.searched.clone_from(&shown.query);
        self.refining.chosen = shown.filters;
        self.refining.literal = shown.as_words;
    }

    /// Refait la recherche affichée, avec ce qui vient de changer.
    fn ask_again(&mut self) {
        if self.searched.is_empty() && !self.refining.is_chosen() {
            self.clear_search();
            return;
        }
        self.fresh_search = true;
        self.newest = self.found.newest;
        let asked = self.wanted(self.searched.clone());
        self.ask_search(asked);
    }

    /// Pourquoi les messages de cet expéditeur ne se cherchent pas.
    pub(super) fn no_sender(&self) -> Option<&'static str> {
        let from = self.message.as_ref().map_or("", |it| it.row.from.as_str());
        (!from.contains('@')).then_some("Ce message ne dit pas l'adresse de son expéditeur")
    }

    /// Tous les messages de l'expéditeur du message ouvert.
    pub(super) fn all_from_sender(&mut self) {
        if self.no_sender().is_some() {
            return;
        }
        let Some(address) = self.message.as_ref().map(|it| it.row.from.clone()) else {
            return;
        };
        self.refining.forget();
        if self.understands() {
            self.query.clear();
            self.refining.choose(&Choice::Person(ChosenPerson {
                message: None,
                address: Some(address),
                role: RoleName::From,
            }));
        } else {
            // Un service ancien le sait par sa grammaire.
            let plain = |it: char| it.is_alphanumeric() || "@.-_".contains(it);
            self.query = if address.chars().all(plain) {
                format!("from:{address}")
            } else {
                format!("from:\"{}\"", address.replace('"', ""))
            };
        }
        self.run_search();
    }
}
