//! « Paramètres » : une page à la place du courrier, avec ses rubriques à gauche.
//!
//! ## Des fenêtres en moins, et leur question
//!
//! Les comptes et les filtres avaient chacun leur fenêtre, dont la croix demandait avant de perdre
//! une saisie. « Retour au courrier » et Échap la remplacent, et posent la même question ; la croix
//! de l'application la pose aussi (`closing`). Passer d'une rubrique à l'autre ne perd rien.
//!
//! La page d'un compte écrit dans le trousseau de cette machine sans passer par l'API : voir
//! `crate::settings`.

use super::column::{Entry, Mark, line};
use super::panes::{BAR, CONTROL, bare};
use super::{SHORTCUTS, Shell, View, key_hint, section};
use crate::look::{Colours, Text};
use crate::worker::Request;

/// Au-delà, une ligne de réglage s'étire sans rien gagner.
const WIDEST: f32 = 680.0;
/// La colonne des rubriques.
const TABS: f32 = 188.0;

/// Les rubriques.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tab {
    General,
    Accounts,
    Filters,
    Keyboard,
    Upkeep,
}

impl Tab {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Accounts,
        Self::Filters,
        Self::Keyboard,
        Self::Upkeep,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::General => "Général",
            Self::Accounts => "Comptes",
            Self::Filters => "Filtres",
            Self::Keyboard => "Clavier",
            Self::Upkeep => "Entretien",
        }
    }
}

/// La page, ouverte ou non.
#[derive(Debug, Default)]
pub(super) struct Pages {
    tab: Option<Tab>,
    /// « Retour au courrier » a été demandé : on part dès que plus rien n'est à moitié saisi.
    leaving: bool,
}

impl Pages {
    pub(super) const fn is_open(&self) -> bool {
        self.tab.is_some()
    }

    pub(super) fn shows(&self, tab: Tab) -> bool {
        self.tab == Some(tab)
    }
}

/// Un choix parmi quelques-uns, tous visibles.
fn choice<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    title: &str,
    all: &[(T, &'static str)],
    current: T,
) -> Option<T> {
    let mut chosen = None;
    ui.label(super::bold(ui, title));
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.spacing_mut().interact_size.y = CONTROL;
        ui.spacing_mut().button_padding.x = 14.0;
        for (value, label) in all {
            let here = *value == current;
            let ink = ui.visuals().strong_text_color();
            let text = egui::RichText::new(*label).color(ink);
            let mut button = egui::Button::new(text);
            if here {
                let edge = crate::theme::accent(ui.ctx());
                button = button.stroke(egui::Stroke::new(1.0, edge));
            }
            if crate::theme::marked(ui, button, here).clicked() {
                chosen = Some(*value);
            }
        }
    });
    ui.add_space(14.0);
    chosen
}

impl Shell {
    /// Ouvre la page sur cette rubrique. Ce qui y était tapé y est encore.
    pub(super) fn show_page(&mut self, tab: Tab) {
        self.pages = Pages {
            tab: Some(tab),
            leaving: false,
        };
        match tab {
            Tab::Accounts if self.settings.is_none() => self.open_settings(),
            Tab::Filters if self.filters.is_none() => self.open_filters(),
            Tab::Upkeep => {
                self.worker.ask(Request::Sources);
                self.jobs_polled = None;
                self.worker.ask(Request::Jobs);
            }
            _ => {}
        }
    }

    /// Demande à revenir au courrier. Une saisie pose d'abord sa question.
    pub(super) fn leave_page(&mut self) {
        self.pages.leaving = true;
        let filters = self.filters.as_ref().is_some_and(|it| it.unsaved());
        let accounts = self.settings.as_ref().is_some_and(|it| it.unsaved());
        if filters {
            self.pages.tab = Some(Tab::Filters);
        } else if accounts {
            self.pages.tab = Some(Tab::Accounts);
        } else {
            self.pages = Pages::default();
            self.filters = None;
            self.settings = None;
        }
    }

    /// La page entière.
    pub(super) fn page(&mut self, root: &mut egui::Ui) {
        let Some(tab) = self.pages.tab else {
            return;
        };
        let none = egui::Frame::NONE;
        let narrow = self.narrow;
        let edge = if narrow { 20.0 } else { 24.0 };
        egui::Panel::top("retour")
            .frame(none)
            .exact_size(BAR)
            .show(root, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(edge);
                    if ui.add(bare(ui, "‹ Retour au courrier")).clicked() {
                        self.leave_page();
                    }
                });
            });
        let mut wanted = None;
        if narrow {
            egui::Panel::top("rubriques").frame(none).show(root, |ui| {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(edge);
                    for it in Tab::ALL {
                        if crate::theme::entry(ui, it == tab, it.label()).clicked() {
                            wanted = Some(it);
                        }
                    }
                });
                ui.add_space(6.0);
            });
        } else {
            egui::Panel::left("rubriques")
                .frame(none)
                .resizable(false)
                .exact_size(TABS)
                .show(root, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.add_space(8.0);
                    for it in Tab::ALL {
                        let entry = Entry::plain(it.label(), Mark::None, it == tab);
                        if line(ui, &entry).response.clicked() {
                            wanted = Some(it);
                        }
                    }
                });
        }
        let margin = egui::Margin {
            left: if narrow { 20 } else { 28 },
            right: 12,
            top: 16,
            bottom: 0,
        };
        egui::CentralPanel::default()
            .frame(none.inner_margin(margin))
            .show(root, |ui| {
                egui::ScrollArea::vertical()
                    // Chaque rubrique garde sa place.
                    .id_salt(("rubrique", tab.label()))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_max_width(WIDEST.min(ui.available_width()));
                        // La taille des boutons du reste de la fenêtre.
                        ui.spacing_mut().interact_size.y = CONTROL;
                        ui.spacing_mut().button_padding.x = 14.0;
                        ui.spacing_mut().item_spacing.y = 6.0;
                        match tab {
                            Tab::General => self.general(ui),
                            Tab::Accounts => self.accounts_page(ui),
                            Tab::Filters => self.filters_page(ui),
                            Tab::Keyboard => shortcuts(ui),
                            Tab::Upkeep => self.upkeep(ui),
                        }
                        ui.add_space(16.0);
                    });
            });
        if let Some(it) = wanted {
            self.show_page(it);
        }
    }

    fn general(&mut self, ui: &mut egui::Ui) {
        let sizes = Text::ALL.map(|it| (it, it.label()));
        if let Some(text) = choice(ui, "Taille du texte", &sizes, self.look.text()) {
            self.look.choose_text(text, ui.ctx());
        }
        ui.separator();
        ui.add_space(8.0);
        let colours = Colours::ALL.map(|it| (it, it.label()));
        if let Some(colours) = choice(ui, "Couleurs", &colours, self.look.colours()) {
            self.look.choose_colours(colours, ui.ctx());
        }
    }

    fn accounts_page(&mut self, ui: &mut egui::Ui) {
        use crate::settings::Outcome;
        let Some(mut page) = self.settings.take() else {
            return;
        };
        let closing = std::mem::take(&mut self.pages.leaving);
        let unsaved = page.unsaved();
        if page.leaving.settle(ui, closing, unsaved) {
            self.leave_page();
            return;
        }
        match page.show(ui, &self.names) {
            Outcome::Adding => self.worker.ask(Request::KnownAccounts),
            Outcome::Declare(form) => self.worker.ask(Request::DeclareAccount(form)),
            Outcome::Submission(form) => self.worker.ask(Request::SetSubmission(form)),
            Outcome::Forget(id) => self.worker.ask(Request::ForgetAccount { id }),
            Outcome::Consent(form) => self.worker.ask(Request::Consent(form)),
            Outcome::Sync(account) => {
                self.worker.ask(Request::StartSync { account });
                self.worker.ask(Request::Jobs);
                // Une moisson lancée sans rien à regarder ressemble à un bouton qui n'a rien fait,
                // et l'utilisateur reclique.
                page.message = Some(
                    "Synchronisation lancée. Sa progression s'affiche en bas de la fenêtre, et \
                     dans « Entretien »."
                        .to_owned(),
                );
                page.failed = false;
            }
            Outcome::Idle => {}
        }
        self.settings = Some(page);
    }

    /// Les filtres passent par l'API, contrairement aux comptes : une règle ne porte aucun secret,
    /// et c'est le démon — distant ou non — qui l'applique.
    pub(super) fn filters_page(&mut self, ui: &mut egui::Ui) {
        use crate::filters::Outcome;
        let Some(mut page) = self.filters.take() else {
            return;
        };
        let closing = std::mem::take(&mut self.pages.leaving);
        let unsaved = page.unsaved();
        if page.leaving.settle(ui, closing, unsaved) {
            // Un compte peut être à moitié saisi à côté : il pose la sienne.
            self.leave_page();
            return;
        }
        page.loading = !self.accounts_known;
        match page.show(ui, &self.accounts, &self.folders, &self.names) {
            Outcome::Idle => {}
            Outcome::Load(account) => self.worker.ask(Request::Filters { account }),
            Outcome::Save(form) => self.worker.ask(Request::SaveFilter(form)),
            Outcome::Delete(id) => {
                if let Some(account) = page.account {
                    self.worker.ask(Request::DeleteFilter { account, id });
                }
            }
            Outcome::Reorder { account, ids } => {
                self.worker.ask(Request::ReorderFilters { account, ids });
            }
            Outcome::Try(id) => self.worker.ask(Request::ApplyFilter { id, dry_run: true }),
            Outcome::Apply(id) => self.worker.ask(Request::ApplyFilter { id, dry_run: false }),
        }
        self.filters = Some(page);
    }

    /// Ce qu'on consulte rarement. La colonne ne montre la boîte d'envoi et les brouillons que
    /// quand ils ont quelque chose ; ici, ils sont toujours là.
    fn upkeep(&mut self, ui: &mut egui::Ui) {
        self.activity_body(ui);
        section(ui, "Envois");
        let mut to = None;
        ui.horizontal(|ui| {
            for (view, name) in [
                (View::Outbox, "Boîte d'envoi"),
                (View::Drafts, "Brouillons de cet ordinateur"),
            ] {
                if ui.button(name).clicked() {
                    to = Some(view);
                }
            }
        });
        if let Some(view) = to {
            self.leave_page();
            // La question, s'il y en a une, d'abord.
            if !self.pages.is_open() {
                self.show_view(view);
            }
        }
    }
}

fn shortcuts(ui: &mut egui::Ui) {
    egui::Grid::new("raccourcis")
        .num_columns(2)
        .spacing([28.0, 8.0])
        .show(ui, |ui| {
            for (key, what) in SHORTCUTS {
                ui.label(key_hint(key));
                ui.label(what);
                ui.end_row();
            }
        });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::super::answers::{Played, written};
    use super::super::writing::tests::{Desk, says};
    use super::*;

    fn typing() -> crate::settings::Page {
        let mut form = crate::settings::AccountForm::new();
        form.host = "atelier".to_owned();
        crate::settings::Page {
            declaring: Some(form),
            ..crate::settings::Page::default()
        }
    }

    #[test]
    fn settings_take_the_window_and_give_the_mail_back() {
        let mut desk = Desk::new();
        let texts = desk.click("Paramètres");
        for label in ["Général", "Comptes", "Filtres", "Clavier", "Entretien"] {
            assert!(says(&texts, label), "{label} : {texts:?}");
        }
        assert!(says(&texts, "Taille du texte") && !says(&texts, "corps"));
        for (tab, shown) in [
            ("Clavier", "Archiver"),
            ("Entretien", "Boîte d'envoi"),
            ("Comptes", "＋ Ajouter un compte…"),
        ] {
            let texts = desk.click(tab);
            assert!(says(&texts, shown), "{tab} : {texts:?}");
        }
        let texts = desk.click("‹ Retour au courrier");
        assert!(says(&texts, "corps"));
        desk.click("Paramètres");
        assert!(says(&desk.press(egui::Key::Escape), "corps"));
    }

    #[test]
    fn a_half_typed_account_is_kept_across_tabs_and_asked_about_on_the_way_out() {
        let mut desk = Desk::new();
        desk.it.shell.settings = Some(typing());
        desk.it.shell.show_page(Tab::Accounts);
        desk.click("Général");
        // On part d'une autre rubrique : la question se pose là où est la saisie.
        let texts = desk.click("‹ Retour au courrier");
        assert!(says(&texts, "Abandonner"), "{texts:?}");
        assert_eq!(
            desk.it
                .shell
                .settings
                .as_ref()
                .unwrap()
                .declaring
                .as_ref()
                .unwrap()
                .host,
            "atelier"
        );
        let texts = desk.click("Continuer la saisie");
        assert!(!says(&texts, "Abandonner") && desk.it.shell.pages.is_open());
        desk.press(egui::Key::Escape);
        let texts = desk.click("Abandonner");
        assert!(says(&texts, "corps") && desk.it.shell.settings.is_none());
    }

    #[test]
    fn a_half_typed_filter_is_asked_about_on_the_way_out() {
        let mut desk = Desk::new();
        desk.it.shell.show_page(Tab::Filters);
        let mut form = crate::filters::Form::new(1);
        desk.it.shell.filters.as_mut().unwrap().editing = Some(form.clone());
        // Le contrôle : un formulaire vierge ne retient personne, son curseur posé.
        desk.play_still();
        assert!(says(&desk.press(egui::Key::Escape), "corps"));
        desk.it.shell.show_page(Tab::Filters);
        form.name = "Factures".to_owned();
        desk.it.shell.filters.as_mut().unwrap().editing = Some(form);
        desk.click("Général");
        assert!(says(&desk.click("‹ Retour au courrier"), "Abandonner"));
        let page = desk.it.shell.filters.as_ref().unwrap();
        assert_eq!(page.editing.as_ref().unwrap().name, "Factures");
        assert!(says(&desk.click("Abandonner"), "corps"));
        assert!(desk.it.shell.filters.is_none());
    }

    /// Un refus se lit une fois : dans la page quand elle est là, en bas sinon.
    #[test]
    fn a_refusal_is_said_once() {
        for (tab, below) in [(Tab::Accounts, false), (Tab::General, true)] {
            let mut desk = Desk::new();
            desk.it.shell.settings = Some(typing());
            desk.it.shell.show_page(tab);
            desk.it.say(crate::worker::Reply::Failed {
                what: "compte",
                message: "le trousseau refuse".to_owned(),
                transport: false,
            });
            let page = desk.it.shell.settings.as_ref().unwrap();
            assert_eq!(page.message.as_deref(), Some("le trousseau refuse"));
            assert_eq!(desk.it.shell.status.is_some(), below, "{tab:?}");
        }
    }

    #[test]
    fn what_is_being_written_waits_behind_the_settings() {
        let mut desk = Desk::new();
        desk.it.shell.compose = Some(written("bonjour", None, 5));
        desk.click("Paramètres");
        desk.it.take();
        // Les touches sont à la page : aucun geste ne vise le message caché derrière.
        for it in [egui::Key::E, egui::Key::Delete, egui::Key::R] {
            desk.press(it);
        }
        assert!(
            desk.it
                .take()
                .iter()
                .all(|it| !matches!(it, Request::Moves(_)))
        );
        assert!(
            !desk.it.shell.reader_visible(),
            "le message caché serait marqué lu"
        );
        desk.click("‹ Retour au courrier");
        assert_eq!(desk.it.shell.compose.as_ref().unwrap().text, "bonjour");
        assert_eq!(desk.it.shell.compose.as_ref().unwrap().window, 5);
    }

    #[test]
    fn the_outbox_and_the_drafts_are_reachable_even_empty() {
        for (name, view) in [
            ("Boîte d'envoi", View::Outbox),
            ("Brouillons de cet ordinateur", View::Drafts),
        ] {
            let mut desk = Desk::new();
            desk.it = Played::new();
            desk.it.shell.show_page(Tab::Upkeep);
            desk.click(name);
            assert!(
                desk.it.shell.view == view && !desk.it.shell.pages.is_open(),
                "{name}"
            );
        }
    }
}
