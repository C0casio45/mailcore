//! La colonne de gauche : les boîtes, les comptes et leurs dossiers, et « Paramètres » au pied.
//!
//! Dans une petite fenêtre elle n'a pas de place à elle : la même s'ouvre d'un bouton de la barre
//! du haut.

use super::rows::{SELECTION_BAR, cut, put};
use super::{HOME, Shell, View};
use crate::look::{Colours, Text};
use crate::theme;

/// Une ligne de compte, et une ligne de dossier sous un compte.
const ACCOUNT_ROW: f32 = 28.0;
const FOLDER_ROW: f32 = 26.0;
/// La place de la flèche.
const ARROW: f32 = 24.0;
const PAD: f32 = 12.0;
/// Ce qui sépare l'accueil, les comptes et ce qui n'est pas parti.
const GROUP_GAP: f32 = 10.0;
const TOP: f32 = 8.0;
/// La colonne ouverte d'un bouton, dans une petite fenêtre.
const FLOATING: f32 = 260.0;

/// Ce qui s'écrit au bout d'une ligne.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    None,
    Count(u64),
    /// Quelque chose attend un geste : ce qui se lit au survol, et combien.
    Alert(&'static str, Option<usize>),
}

/// Une ligne à dessiner.
struct Entry<'a> {
    label: &'a str,
    /// Le nom entier, au survol.
    full: Option<&'a str>,
    mark: Mark,
    here: bool,
    depth: usize,
    /// `Some(vrai)` : dépliée. `None` : rien à déplier.
    open: Option<bool>,
}

impl<'a> Entry<'a> {
    const fn plain(label: &'a str, mark: Mark, here: bool) -> Self {
        Self {
            label,
            full: None,
            mark,
            here,
            depth: 0,
            open: None,
        }
    }
}

/// Ce qu'une ligne a reçu.
struct Done {
    response: egui::Response,
    fold: bool,
}

/// Une ligne : toute sa largeur se clique, sa flèche la déplie.
fn line(ui: &mut egui::Ui, it: &Entry<'_>) -> Done {
    let height = if it.depth == 0 {
        ACCOUNT_ROW
    } else {
        FOLDER_ROW
    };
    let size = egui::vec2(ui.available_width(), height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let said = match &it.mark {
        Mark::None => it.label.to_owned(),
        Mark::Count(n) => format!("{}, {n} non lus", it.label),
        Mark::Alert(why, _) => format!("{}, {why}", it.label),
    };
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, it.here, &said)
    });
    // Un dossier est en retrait de son compte, et les siens de lui.
    let indent = match it.depth {
        0 => 0.0,
        #[allow(clippy::cast_precision_loss)]
        deep => PAD + (deep - 1) as f32 * 14.0,
    };
    let left = rect.left() + indent;
    let fold = it.open.map(|open| {
        let place = egui::Rect::from_min_size(
            egui::pos2(left, rect.top()),
            egui::vec2(ARROW, rect.height()),
        );
        let what = if open { "Replier" } else { "Déplier" };
        let arrow = ui
            .interact(place, response.id.with("plier"), egui::Sense::click())
            .on_hover_text(what);
        let said = format!("{what} {}", it.label);
        arrow.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &said));
        (arrow, open)
    });

    let (text, weak, strong) = (
        ui.visuals().widgets.noninteractive.fg_stroke.color,
        ui.visuals().weak_text_color(),
        ui.visuals().strong_text_color(),
    );
    let accent = theme::accent(ui.ctx());
    let painter = ui.painter();
    if it.here {
        painter.rect_filled(
            rect,
            egui::CornerRadius::ZERO,
            ui.visuals().selection.bg_fill,
        );
        let bar = egui::Rect::from_min_size(rect.min, egui::vec2(SELECTION_BAR, height));
        painter.rect_filled(bar, egui::CornerRadius::ZERO, accent);
    } else if ui.rect_contains_pointer(rect) {
        painter.rect_filled(rect, egui::CornerRadius::ZERO, theme::row_hover(ui.ctx()));
    }
    if response.has_focus() {
        let stroke = egui::Stroke::new(1.0, accent);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    if let Some((arrow, open)) = &fold {
        let color = if arrow.hovered() || arrow.has_focus() {
            strong
        } else {
            weak
        };
        triangle(painter, arrow.rect.center(), *open, color);
    }

    let small = egui::FontId::proportional(theme::BODY_SIZE);
    let mut right = rect.right() - PAD;
    let mark = match &it.mark {
        Mark::None => None,
        Mark::Count(n) => Some((n.to_string(), if it.here { text } else { weak })),
        Mark::Alert(_, None) => Some(("⚠".to_owned(), theme::warn(ui.ctx()))),
        Mark::Alert(_, Some(n)) => Some((format!("⚠ {n}"), theme::warn(ui.ctx()))),
    };
    if let Some((mark, color)) = mark {
        let mark = painter.layout_no_wrap(mark, small.clone(), color);
        right -= mark.size().x;
        put(ui, rect, right, mark, color);
        right -= 8.0;
    }
    let start = left + ARROW;
    let color = if it.depth == 0 { strong } else { text };
    let name = cut(ui, it.label, small, color, right - start);
    let elided = name.elided;
    put(ui, rect, start, name, color);

    // Le nom coupé, ou l'adresse qu'il abrège, et ce que le signe veut dire.
    let mut hover: Vec<&str> = Vec::new();
    hover.extend(elided.then_some(it.label));
    hover.extend(it.full);
    if let Mark::Alert(why, _) = &it.mark {
        hover.push(why);
    }
    let response = if hover.is_empty() {
        response
    } else {
        response.on_hover_text(hover.join("\n"))
    };
    let fold = fold.is_some_and(|(arrow, _)| arrow.clicked());
    Done { response, fold }
}

/// La flèche d'une ligne : vers la droite repliée, vers le bas dépliée.
pub(super) fn triangle(
    painter: &egui::Painter,
    center: egui::Pos2,
    open: bool,
    color: egui::Color32,
) {
    let points = if open {
        [(-4.5, -2.5), (4.5, -2.5), (0.0, 2.5)]
    } else {
        [(-2.5, -4.5), (2.5, 0.0), (-2.5, 4.5)]
    };
    painter.add(egui::Shape::convex_polygon(
        points
            .iter()
            .map(|(x, y)| center + egui::vec2(*x, *y))
            .collect(),
        color,
        egui::Stroke::NONE,
    ));
}

/// La flèche d'un bouton, et le blanc qui la sépare du mot.
const ARROW_ROOM: f32 = 10.0;

/// Un bouton qui ouvre un menu : sa flèche le dit. `said` est ce qu'un lecteur d'écran annonce.
pub(super) fn drop_button(
    ui: &mut egui::Ui,
    text: impl Into<egui::WidgetText>,
    said: &str,
) -> egui::Response {
    let place = egui::Id::new("flèche");
    // Le blanc devant la flèche est dans sa place : collée au mot, elle se lit comme un signe.
    let arrow = egui::Atom::custom(place, egui::vec2(ARROW_ROOM, 9.0));
    let shown = egui::Button::new((text.into(), arrow))
        .min_size(egui::vec2(0.0, super::panes::CONTROL))
        .atom_ui(ui);
    if let Some(rect) = shown.rect(place) {
        let color = ui.style().interact(&shown.response).text_color();
        let end = rect.right_center();
        let points = [(-7.0, -2.0), (0.0, -2.0), (-3.5, 2.5)];
        ui.painter().add(egui::Shape::convex_polygon(
            points
                .iter()
                .map(|(x, y)| end + egui::vec2(*x, *y))
                .collect(),
            color,
            egui::Stroke::NONE,
        ));
    }
    let response = shown.response;
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), said));
    response
}

impl Shell {
    /// La colonne : l'accueil, les comptes, ce qui n'est pas parti, et « Paramètres » en bas.
    ///
    /// 96 dossiers sur 11 comptes : les comptes sont repliés, et chaque nom ouvre sa boîte.
    pub(super) fn folders_pane(&mut self, ui: &mut egui::Ui) {
        let all = ui.available_rect_before_wrap();
        // « Paramètres » reste en vue quand les dossiers défilent.
        let foot = egui::Rect::from_min_max(
            egui::pos2(
                all.left(),
                (all.bottom() - ACCOUNT_ROW - TOP).max(all.top()),
            ),
            all.max,
        );
        let above = egui::Rect::from_min_max(all.min, egui::pos2(all.right(), foot.top()));
        ui.scope_builder(egui::UiBuilder::new().max_rect(above), |ui| {
            egui::ScrollArea::vertical()
                .id_salt("boites")
                .auto_shrink([false, false])
                .show(ui, |ui| self.boxes(ui));
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(foot), |ui| {
            let done = line(ui, &Entry::plain("Paramètres", Mark::None, false));
            // Dans la colonne flottante, c'est un sous-menu : egui n'a qu'un menu ouvert à la
            // fois, et en ouvrir un second fermerait celui qui le porte.
            if egui::containers::menu::is_in_menu(ui) {
                let menu = egui::containers::menu::SubMenu::new();
                menu.show(ui, &done.response, |ui| self.main_menu(ui));
                return;
            }
            egui::Popup::menu(&done.response)
                .id(settings_menu())
                .align(egui::RectAlign::TOP_START)
                .show(|ui| self.main_menu(ui));
        });
    }

    /// Le bouton qui ouvre la colonne dans une petite fenêtre : là où l'on est, et combien n'est
    /// pas lu.
    pub(super) fn column_button(&mut self, ui: &mut egui::Ui) {
        let (name, unread) = self.whereabouts();
        // Le compte passe devant la recherche, mais pas au point de la chasser.
        let name = super::elide(&name, 28);
        let mut text = egui::text::LayoutJob::default();
        // Le nom, puis le nombre en gris : un seul bouton.
        let font = egui::FontId::proportional(theme::BODY_SIZE);
        let strong = ui.visuals().strong_text_color();
        let weak = ui.visuals().weak_text_color();
        let format = |color| egui::TextFormat::simple(font.clone(), color);
        text.append(&name, 0.0, format(strong));
        if unread > 0 {
            text.append(&unread.to_string(), 8.0, format(weak));
        }
        let said = format!("{name}, {unread} non lus. Changer de dossier");
        let response = drop_button(ui, text, &said);
        egui::Popup::menu(&response)
            .id(floating())
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .frame(egui::Frame::menu(ui.style()).inner_margin(0))
            .width(FLOATING)
            .show(|ui| {
                // La hauteur de la fenêtre, moins la barre du haut : la liste défile dedans.
                ui.set_height((ui.ctx().content_rect().height() - 72.0).max(120.0));
                ui.set_width(FLOATING);
                if self.floating_pane(ui) {
                    ui.close();
                }
            });
    }

    /// La colonne flottante. Vrai quand on y a choisi où aller : elle n'a plus d'objet.
    fn floating_pane(&mut self, ui: &mut egui::Ui) -> bool {
        let before = (self.current, self.view, self.results.is_some());
        self.folders_pane(ui);
        before != (self.current, self.view, self.results.is_some())
    }

    /// Où l'on est, tel que la barre d'une petite fenêtre le dit, et ce qui n'y est pas lu.
    fn whereabouts(&self) -> (String, u64) {
        match self.view {
            View::Outbox => return ("Boîte d'envoi".to_owned(), 0),
            View::Drafts => return ("Brouillons".to_owned(), 0),
            View::Activity => return ("Activité".to_owned(), 0),
            View::Messages => {}
        }
        let Some(folder) = self.folder() else {
            return ("Dossiers".to_owned(), 0);
        };
        let name = crate::side::label(folder, &self.folders);
        if folder.id == HOME || !self.names.several() {
            return (name, folder.unread);
        }
        let account = self.names.short(folder.account_id, &folder.account);
        if folder.kind == "inbox" {
            (account.to_owned(), folder.unread)
        } else {
            (format!("{account}, {name}"), folder.unread)
        }
    }

    /// Les lignes qui défilent.
    fn boxes(&mut self, ui: &mut egui::Ui) {
        ui.add_space(TOP);
        if self.folders.is_empty() {
            ui.horizontal(|ui| {
                ui.add_space(PAD);
                let hint = self.where_to_set("Ajouter un compte…");
                ui.add(
                    egui::Label::new(egui::RichText::new(format!("Aucun dossier. {hint}")).weak())
                        .wrap(),
                );
            });
        }
        let mut to_open = None;
        let mut to_show = None;
        let mut to_fold = None;
        let here = self
            .current
            .filter(|_| self.view == View::Messages && self.results.is_none());
        // Replié, un compte répond du dossier qu'il cache.
        let within = here
            .and_then(|id| self.folders.iter().find(|it| it.id == id))
            .map(|it| (it.account_id, it.account.as_str()));
        let count = |unread: u64| match unread {
            0 => Mark::None,
            n => Mark::Count(n),
        };
        if let Some(home) = &self.home {
            let entry = Entry::plain(&home.path, count(home.unread), here == Some(HOME));
            if line(ui, &entry).response.clicked() {
                to_open = Some(HOME);
            }
            ui.add_space(GROUP_GAP);
        }
        for it in &self.side {
            let folder = it
                .folder
                .and_then(|id| self.folders.iter().find(|folder| folder.id == id));
            let owner = folder.map(|it| (it.account_id, it.account.as_str()));
            let entry = if it.account {
                let locked = |id: i64| {
                    let mut details = self.details.iter();
                    details.any(|it| it.id == id && crate::problem::locked(it))
                };
                let mark = if owner.and_then(|it| it.0).is_some_and(locked) {
                    Mark::Alert("son courrier n'arrive plus", None)
                } else if it.open == Some(true) {
                    // Déplié, le compte laisse sa boîte de réception porter le nombre.
                    Mark::None
                } else {
                    count(it.unread)
                };
                Entry {
                    label: &it.label,
                    full: owner.and_then(|(id, name)| self.names.full(id, name)),
                    mark,
                    here: it.open != Some(true) && within.is_some() && within == owner,
                    depth: 0,
                    open: it.open,
                }
            } else {
                Entry {
                    label: &it.label,
                    full: None,
                    mark: count(it.unread),
                    here: here.is_some() && it.folder == here,
                    depth: it.depth,
                    open: it.open,
                }
            };
            let done = line(ui, &entry);
            if done.fold || (done.response.clicked() && it.folder.is_none()) {
                // Un compte sans boîte de réception n'a rien à ouvrir : son nom le déplie.
                to_fold = Some(it.key.clone());
            } else if done.response.clicked() {
                to_open = it.folder;
            }
        }

        // **Ce qui n'est pas encore parti**, et seulement quand il y en a : une ligne vide en
        // permanence est une ligne à lire.
        let waiting = self.waiting();
        let entries = [
            (View::Drafts, "Brouillons", count(self.drafts.len() as u64)),
            (View::Outbox, "Boîte d'envoi", waiting),
        ];
        let mut first = true;
        for (view, name, mark) in entries {
            if mark == Mark::None && self.view != view {
                continue;
            }
            if std::mem::take(&mut first) {
                ui.add_space(GROUP_GAP);
            }
            let entry = Entry::plain(name, mark, self.view == view);
            if line(ui, &entry).response.clicked() {
                to_show = Some(view);
            }
        }
        if let Some(key) = to_fold {
            self.folds.toggle(&key);
            self.lay_the_column();
        }
        if let Some(id) = to_open {
            self.open_folder(id);
        }
        if let Some(view) = to_show {
            self.show_view(view);
        }
    }

    /// Ce que la file d'envoi a à dire. Un doute et un refus demandent une décision : ils passent
    /// devant le compte de ce qui part tout seul.
    fn waiting(&self) -> Mark {
        let to_decide = |it: &&mailapi::dto::Outgoing| it.doubtful || it.state == "failed";
        let deciding = self.outbox.iter().filter(to_decide).count();
        if deciding > 0 {
            return Mark::Alert("à décider", Some(deciding));
        }
        let leaving = self
            .outbox
            .iter()
            .filter(|it| it.state == "queued" || it.state == "sending" || it.in_flight)
            .count();
        match leaving {
            0 => Mark::None,
            n => Mark::Count(n as u64),
        }
    }

    /// Ce qu'on règle ou qu'on consulte rarement, sous « Paramètres ».
    fn main_menu(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(230.0);
        ui.spacing_mut().interact_size.y = 30.0;
        if ui.button("Comptes").clicked() {
            self.show_settings(ui.ctx());
            ui.close();
        }
        if ui
            .button("Filtres")
            .on_hover_text("Ranger le courrier qui arrive dans des dossiers")
            .clicked()
        {
            if self.filters.is_some() {
                crate::window::raise(ui.ctx(), super::FILTERS_WINDOW);
            } else {
                self.open_filters();
            }
            ui.close();
        }
        ui.separator();
        ui.menu_button("Taille du texte", |ui| {
            for text in Text::ALL {
                if ui
                    .selectable_label(self.look.text() == text, text.label())
                    .clicked()
                {
                    self.look.choose_text(text, ui.ctx());
                    ui.close();
                }
            }
        });
        ui.menu_button("Couleurs", |ui| {
            for colours in Colours::ALL {
                if ui
                    .selectable_label(self.look.colours() == colours, colours.label())
                    .clicked()
                {
                    self.look.choose_colours(colours, ui.ctx());
                    ui.close();
                }
            }
        });
        ui.separator();
        // Du travail de fond n'est pas une tâche — rien à annuler —, mais il doit pouvoir se voir.
        let activity = if self.catching_up() {
            format!("Activité ({} en cours)", self.background_label())
        } else {
            "Activité".to_owned()
        };
        for (view, name) in [
            (View::Outbox, "Boîte d'envoi"),
            (View::Drafts, "Brouillons de cet ordinateur"),
            (View::Activity, activity.as_str()),
        ] {
            if ui.button(name).clicked() {
                self.show_view(view);
                ui.close();
            }
        }
        ui.menu_button("Raccourcis clavier", |ui| {
            egui::Grid::new("raccourcis").num_columns(2).show(ui, |ui| {
                for (key, what) in super::SHORTCUTS {
                    ui.label(super::key_hint(key));
                    ui.label(what);
                    ui.end_row();
                }
            });
        });
    }
}

/// Le menu « Paramètres ». Fixe pour la même raison que [`floating`].
pub(super) fn settings_menu() -> egui::Id {
    egui::Id::new("menu-parametres")
}

/// La colonne flottante. Son nom est fixe : la capture l'ouvre sans clic.
pub(super) fn floating() -> egui::Id {
    egui::Id::new("colonne-flottante")
}
