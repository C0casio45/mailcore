//! La disposition : la barre du haut, les trois zones, la ligne de problème et le bas de fenêtre.
//!
//! ## Une seule grille
//!
//! La barre reprend les zones d'en dessous : « Écrire » est au-dessus de la colonne, la recherche
//! au-dessus de la liste, les gestes au-dessus du message. Sans message ouvert, la liste a toute
//! la largeur : un volet qui dit « aucun message ouvert » prend la place de la liste pour rien.
//!
//! Sous [`NARROW`], il n'y a de la place que pour une zone : la colonne s'ouvre d'un bouton, et le
//! message prend la place de la liste.

use super::column::drop_button;
use super::dates::list_date;
use super::moving::{Goal, MOVE_KEY, Offer, TRASH_KEY};
use super::pages::Tab;
use super::{
    Answer, EVERYONE_KEY, FORWARD_KEY, REPLY_KEY, SENDER_KEY, Shell, UNREAD_KEY, View, WRITE_KEY,
    elide, elide_address, fill_panel, job_label, kept_panel, keyed, with_key,
};
use crate::problem::{Fix, Problem};
use crate::spoken::Spoken as _;
use crate::theme;
use crate::worker::Request;

/// La barre du haut.
pub(super) const BAR: f32 = 48.0;
/// Un bouton de la barre, un champ : la même hauteur partout.
pub(super) const CONTROL: f32 = 30.0;
/// La largeur des gestes d'un message, la même pour tous : ils ne bougent pas d'un message à
/// l'autre.
const ACTION: f32 = 92.0;
const GAP: f32 = 8.0;
const EDGE: f32 = 12.0;

/// En dessous, la liste et le message ne tiennent pas côte à côte. En points : une grande taille
/// de texte y mène aussi.
const NARROW: f32 = 1_060.0;
pub(super) const SIDE_DEFAULT: f32 = 188.0;
const SIDE_MIN: f32 = 160.0;
const SIDE_MAX: f32 = 360.0;
/// La liste à côté d'un message : assez pour l'expéditeur, un sujet court, le compte et la date.
pub(super) const LIST_MIN: f32 = 440.0;
const LIST_DEFAULT: f32 = 524.0;
/// Le message : ce qu'il faut pour ses gestes, et pour soixante signes par ligne.
const READER_MIN: f32 = 400.0;
/// Ce que la liste lui laisse tant que personne n'a tiré le bord.
const READER_ROOM: f32 = 424.0;
/// Le champ de recherche quand rien n'est ouvert.
const SEARCH: f32 = 500.0;
/// Le pied d'un message, où l'on répond.
const FOOT: f32 = 60.0;
const ANSWER: f32 = 36.0;
/// La marge du message, qui est aussi celle de ses gestes.
const READER_EDGE: f32 = 20.0;

/// Ce que dure une phrase qui ne demande rien. Un échec, lui, reste.
const FADE: std::time::Duration = std::time::Duration::from_secs(12);
/// Le temps qu'un essai a pour répondre avant qu'on puisse en refaire un.
const RETRY: f64 = 3.0;

/// Les largeurs d'une fenêtre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Zones {
    /// Une seule zone à la fois.
    pub narrow: bool,
    pub side: f32,
    /// La liste, quand un message est ouvert à côté.
    pub list: f32,
}

impl Zones {
    /// Ce que l'utilisateur a choisi, borné à la place réelle.
    pub(super) fn of(width: f32, side: f32, list: Option<f32>) -> Self {
        let narrow = width < NARROW;
        let side = side.clamp(
            SIDE_MIN,
            (width - LIST_MIN - READER_MIN).clamp(SIDE_MIN, SIDE_MAX),
        );
        let most = (width - side - READER_MIN).max(LIST_MIN);
        let list = list
            .unwrap_or_else(|| LIST_DEFAULT.min(width - side - READER_ROOM))
            .clamp(LIST_MIN, most);
        Self { narrow, side, list }
    }
}

/// Une bande où l'on pose de gauche à droite, au milieu de la hauteur.
fn strip(ui: &mut egui::Ui, rect: egui::Rect, contents: impl FnOnce(&mut egui::Ui)) {
    let layout = egui::Layout::left_to_right(egui::Align::Center);
    let builder = egui::UiBuilder::new().max_rect(rect).layout(layout);
    ui.scope_builder(builder, |ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        ui.spacing_mut().button_padding = egui::vec2(14.0, 4.0);
        ui.spacing_mut().interact_size.y = CONTROL;
        contents(ui);
    });
}

/// Un geste sans fond : il se lit comme un lien.
pub(super) fn bare(ui: &egui::Ui, text: &str) -> theme::Bare {
    theme::link(ui, text)
}

/// Un champ à remplir, qui n'est encore qu'un bouton.
fn answer_line(ui: &mut egui::Ui, rect: egui::Rect, label: &str) -> egui::Response {
    let id = ui.id().with("répondre");
    let line = ui.interact(rect, id, egui::Sense::click());
    line.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let visuals = ui.visuals();
    let edge = if line.hovered() || line.has_focus() {
        theme::accent(ui.ctx())
    } else {
        theme::border(ui.ctx())
    };
    let none = egui::CornerRadius::ZERO;
    let stroke = egui::Stroke::new(1.0, edge);
    ui.painter().rect(
        rect,
        none,
        if line.is_pointer_button_down_on() {
            theme::row_ground(ui.ctx(), false, true, true).unwrap_or(visuals.extreme_bg_color)
        } else {
            visuals.extreme_bg_color
        },
        stroke,
        egui::StrokeKind::Inside,
    );
    let font = egui::FontId::proportional(theme::BODY_SIZE);
    let color = if line.hovered() {
        visuals.strong_text_color()
    } else {
        visuals.weak_text_color()
    };
    let said = super::rows::cut(ui, label, font, color, rect.width() - 30.0);
    let at = egui::pos2(rect.left() + 15.0, rect.center().y - said.size().y / 2.0);
    ui.painter().galley(at, said, color);
    line.on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl Shell {
    fn zones(&self, width: f32) -> Zones {
        Zones::of(width, self.side_width, self.list_width)
    }

    /// Un message occupe son volet, ou l'attend.
    pub(super) fn is_reading(&self) -> bool {
        self.view == View::Messages && self.selected.is_some()
    }

    /// Le volet de droite est pris : on lit, ou on écrit.
    pub(super) fn has_a_pane(&self) -> bool {
        self.is_reading() || self.is_picking() || self.compose.is_some() || self.editor.is_some()
    }

    /// Une question ou un menu est par-dessus : les touches sont à lui.
    pub(super) fn is_covered(&self) -> bool {
        self.is_under_a_question() || self.recalled.is_open()
    }

    /// La même chose, sans les recherches récentes : leur champ garde le curseur, il n'y a rien à rendre.
    fn is_under_a_question(&self) -> bool {
        self.menu_open || self.is_closing() || self.following.is_some()
    }

    /// Les panneaux.
    pub(super) fn panes(&mut self, root: &mut egui::Ui) {
        self.menu_open = egui::Popup::is_any_open(root.ctx());
        let covered = self.is_under_a_question();
        self.under.follow(root.ctx(), covered, self.menu_open);
        // Un seul fond sous tout : les panneaux n'ont pas de cadre, et ce qu'aucun ne peint
        // laisserait voir le vide de la fenêtre.
        let fill = root.visuals().panel_fill;
        root.painter()
            .rect_filled(root.max_rect(), egui::CornerRadius::ZERO, fill);
        self.follow_picking();
        let zones = self.zones(root.available_width());
        // La fenêtre rétrécit pendant qu'on lit : c'est le message qu'on garde.
        if zones.narrow && !self.narrow && self.has_a_pane() {
            self.reader_front = true;
        }
        self.narrow = zones.narrow;
        let none = egui::Frame::NONE;
        if self.pages.is_open() {
            self.fade_status(root.ctx());
            if self.has_status() {
                egui::Panel::bottom("etat")
                    .frame(none)
                    .resizable(false)
                    .exact_size(40.0)
                    .show(root, |ui| self.status_bar(ui));
            }
            self.page(root);
            return;
        }
        egui::Panel::top("barre")
            .frame(none)
            .exact_size(BAR)
            .show(root, |ui| self.top_bar(ui));
        // Seulement quand elle a quelque chose à dire. En bas, elle raccourcit la liste sans
        // décaler aucune ligne.
        self.fade_status(root.ctx());
        if self.has_status() {
            egui::Panel::bottom("etat")
                .frame(none)
                .resizable(false)
                .exact_size(40.0)
                .show(root, |ui| self.status_bar(ui));
        }
        if zones.narrow {
            // Choisir demande la liste.
            let reading = self.has_a_pane() && self.reader_front && !self.is_picking();
            egui::CentralPanel::default().frame(none).show(root, |ui| {
                if reading {
                    self.reading_zone(ui);
                } else {
                    self.centre(ui);
                }
            });
            return;
        }
        let mut side = zones.side;
        let most = (root.available_width() - LIST_MIN - READER_MIN).clamp(SIDE_MIN, SIDE_MAX);
        if kept_panel(
            root,
            egui::Panel::left("dossiers").frame(none),
            "dossiers",
            &mut side,
            SIDE_MIN..=most,
            |ui| {
                fill_panel(ui);
                self.folders_pane(ui);
            },
        ) {
            self.side_width = side;
        }
        if self.has_a_pane() {
            let mut list = zones.list;
            let most = (root.available_width() - READER_MIN).max(LIST_MIN);
            if kept_panel(
                root,
                egui::Panel::left("liste").frame(none),
                "liste",
                &mut list,
                LIST_MIN..=most,
                |ui| {
                    fill_panel(ui);
                    self.centre(ui);
                },
            ) {
                self.list_width = Some(list);
            }
            egui::CentralPanel::default()
                .frame(none)
                .show(root, |ui| self.reading_zone(ui));
        } else {
            egui::CentralPanel::default()
                .frame(none)
                .show(root, |ui| self.centre(ui));
        }
    }

    pub(super) fn reading_zone(&mut self, ui: &mut egui::Ui) {
        if self.is_picking() {
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: 20,
                    right: 20,
                    top: 12,
                    bottom: 0,
                })
                .show(ui, |ui| self.picked_pane(ui));
            return;
        }
        if self.editor.is_some() {
            Self::writing_frame().show(ui, |ui| self.signature_zone(ui));
            return;
        }
        let room = ui.available_height();
        let height = Self::answer_height(room);
        // Pas la place pour deux : la réponse la prend, et « Retour » rend le message.
        if self.covers_the_reader() || (self.compose.is_some() && height >= room) {
            Self::writing_frame().show(ui, |ui| self.compose_zone(ui));
            return;
        }
        if self.compose.is_some() {
            egui::Panel::bottom("réponse")
                .frame(egui::Frame::NONE)
                .resizable(false)
                .exact_size(height)
                .show(ui, |ui| {
                    Self::writing_frame().show(ui, |ui| self.compose_zone(ui));
                });
        } else {
            self.foot(ui);
        }
        egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: 20,
                right: 20,
                top: 12,
                bottom: 0,
            })
            .show(ui, |ui| self.reader_pane(ui));
    }

    /// Répondre, au pied du message : là où la lecture s'arrête, et en nommant la personne.
    fn foot(&mut self, ui: &mut egui::Ui) {
        let Some(who) = self.answered() else {
            return;
        };
        let can_send = self.default_sender().is_some();
        let label = format!("Répondre à {who}…");
        let why_not = self.cannot_write();
        let mut clicked = false;
        egui::Panel::bottom("pied")
            .frame(egui::Frame::NONE)
            .resizable(false)
            .exact_size(FOOT)
            .show(ui, |ui| {
                let room = ui
                    .available_rect_before_wrap()
                    .shrink2(egui::vec2(READER_EDGE, (FOOT - ANSWER) / 2.0));
                ui.add_enabled_ui(can_send, |ui| {
                    let line = answer_line(ui, room, &label);
                    clicked = line
                        .on_hover_text(with_key("Répond à l'expéditeur", REPLY_KEY))
                        .on_disabled_hover_text(why_not)
                        .clicked();
                });
            });
        if clicked {
            self.start_reply(false);
        }
    }

    /// À qui irait la réponse, quand le message ouvert peut en recevoir une d'ici.
    fn answered(&self) -> Option<String> {
        let message = self.message.as_ref()?;
        let trashed = self.results.is_none() && self.folder().is_some_and(|it| it.kind == "trash");
        if !self.acts_on_shown() || self.parts.is_previewing() || trashed {
            return None;
        }
        // L'adresse, quand la réponse irait ailleurs qu'à l'expéditeur : son nom mentirait.
        let asked = super::answers_of(message);
        if asked.elsewhere() {
            return Some(asked.briefly());
        }
        let row = &message.row;
        let short = super::rows::short(row);
        let name = mailapi::sender::honest_name(short.from_name.as_deref(), &short.from);
        Some(name.map_or_else(|| elide_address(&row.from, 60), |it| elide(it, 60)))
    }

    /// La zone du milieu : la liste, ou la vue qui prend sa place.
    ///
    /// **Son identifiant est fixe.** Elle change de panneau quand un message s'ouvre à côté, et
    /// egui range le défilement et le focus sous l'identifiant du panneau : sans ça, la liste
    /// remontait en haut à chaque ouverture.
    fn centre(&mut self, ui: &mut egui::Ui) {
        let builder = egui::UiBuilder::new()
            .id(egui::Id::new("centre"))
            .max_rect(ui.available_rect_before_wrap());
        ui.scope_builder(builder, |ui| {
            self.problem_line(ui);
            if self.view == View::Messages {
                self.list_pane(ui);
                return;
            }
            egui::Frame::NONE
                .inner_margin(egui::Margin {
                    left: if self.narrow { 20 } else { 28 },
                    right: 12,
                    top: 8,
                    bottom: 0,
                })
                .show(ui, |ui| match self.view {
                    View::Messages => {}
                    View::Outbox => self.outbox_view(ui),
                    View::Drafts => self.drafts_view(ui),
                });
        });
    }

    /// La barre du haut : écrire, chercher, et les gestes du message ouvert.
    pub(super) fn top_bar(&mut self, ui: &mut egui::Ui) {
        let all = ui.available_rect_before_wrap();
        let bar = egui::Rect::from_min_size(all.min, egui::vec2(all.width(), BAR));
        let part = |from: f32, to: f32| {
            egui::Rect::from_min_max(
                egui::pos2(from, bar.top() + 9.0),
                egui::pos2(to.max(from), bar.top() + 9.0 + CONTROL),
            )
        };
        let zones = self.zones(bar.width());
        if zones.narrow {
            // L'aperçu d'une pièce a son propre retour, et Échap le prend d'abord.
            if self.is_picking() {
                strip(ui, part(bar.left() + EDGE, bar.right() - EDGE), |ui| {
                    self.picking_actions(ui);
                });
                return;
            }
            let writing = self.compose.is_some() || self.editor.is_some();
            let front =
                self.has_a_pane() && self.reader_front && (writing || !self.parts.is_previewing());
            let edge = if front { READER_EDGE } else { EDGE };
            strip(ui, part(bar.left() + edge, bar.right() - EDGE), |ui| {
                if front {
                    if writing {
                        let hint = "Ce qui est écrit est gardé dans les brouillons";
                        if ui.add(bare(ui, "‹ Retour")).on_hover_text(hint).clicked() {
                            self.step_back();
                        }
                        return;
                    }
                    if ui.add(bare(ui, "‹ Retour à la liste")).clicked() {
                        self.reader_front = false;
                    }
                    ui.add_space(4.0);
                    self.message_actions(ui);
                    return;
                }
                ui.spacing_mut().item_spacing.x = EDGE;
                self.column_button(ui);
                let write = 62.0;
                let room = ui.available_width() - write - EDGE;
                self.search_field(ui, room.max(80.0));
                self.write_button(ui, write);
            });
            return;
        }
        let list = bar.left() + zones.side;
        strip(ui, part(bar.left() + EDGE, list - EDGE), |ui| {
            self.write_button(ui, ui.available_width());
        });
        // Les gestes du message s'en vont pendant qu'on écrit.
        let beside = (self.is_reading() || self.is_picking())
            && self.compose.is_none()
            && self.editor.is_none();
        let end = list + zones.list;
        let room = zones.list - 2.0 * EDGE;
        strip(ui, part(list + EDGE, end - EDGE), |ui| {
            // Le même champ, message ouvert ou non : il ne saute pas quand on clique une ligne.
            self.search_field(ui, room.min(SEARCH));
        });
        if beside && !self.parts.is_previewing() {
            strip(ui, part(end + READER_EDGE, bar.right() - EDGE), |ui| {
                self.message_actions(ui);
            });
        }
    }

    /// « Écrire » est le seul bouton plein : c'est l'action, le reste se consulte. Désactivé quand
    /// aucun compte ne peut envoyer, et il dit pourquoi — critère 8.
    fn write_button(&mut self, ui: &mut egui::Ui, width: f32) {
        let refusal = self.cannot_write();
        let button = theme::primary("Écrire");
        let clicked = ui
            .add_enabled_ui(self.default_sender().is_some(), |ui| {
                ui.add_sized([width, CONTROL], button)
            })
            .inner
            .on_hover_text(with_key("Nouveau message", WRITE_KEY))
            .on_disabled_hover_text(refusal)
            .clicked();
        if clicked {
            self.start_compose();
        }
    }

    /// Le champ de recherche, et ce qui l'efface.
    fn search_field(&mut self, ui: &mut egui::Ui, width: f32) {
        // Seulement ce qui change ce qu'on peut faire : la recherche ne répond pas.
        let hint = match &self.hello {
            Some(hello) if hello.search_opening => "La recherche se prépare…",
            Some(hello) if !hello.search_available => "Recherche indisponible",
            Some(hello) if hello.search_upgrading => "Rechercher (amélioration en cours)",
            _ => "Rechercher",
        };
        let clearing = self.results.is_some() || !self.query.is_empty();
        let right = if clearing { 66 } else { 10 };
        self.recall_keys(ui);
        let edit = egui::TextEdit::singleline(&mut self.query)
            .margin(egui::Margin {
                left: 11,
                right,
                top: 0,
                bottom: 0,
            })
            .vertical_align(egui::Align::Center)
            .hint_text(hint);
        let field = ui.add_sized([width, CONTROL], edit).named("Rechercher");
        self.recall_list(&field);
        if !field.has_focus() {
            let stroke = egui::Stroke::new(1.0, theme::border(ui.ctx()));
            ui.painter().rect_stroke(
                field.rect,
                egui::CornerRadius::ZERO,
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        let field = field.on_hover_text(
            "Des mots, \"une phrase exacte\", ou from:nom pour un expéditeur. Touche / ou Ctrl+F.",
        );
        let upgrading = (self.hello.as_ref()).is_some_and(|it| it.search_upgrading);
        let field = if upgrading {
            field.on_hover_text(
                "La recherche répond déjà. Les accents oubliés et les pluriels seront reconnus à la \
                 fin de l'indexation, en tâche de fond.",
            )
        } else {
            field
        };
        if std::mem::take(&mut self.focus_search) {
            field.request_focus();
        }
        // La touche est prise ici : le clavier de la liste, lu plus loin dans la même image, y
        // verrait sinon « ouvrir le message choisi ».
        let enter = |input: &mut egui::InputState| {
            input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
        };
        if field.lost_focus() && ui.input_mut(enter) {
            self.run_search();
        }
        // Échap aussi, et pour la même raison : il fermait le message ou la rédaction d'à côté, ou
        // perdait la recherche. Il ne quitte que le champ, qui redit ce qui est cherché.
        let escape = |input: &mut egui::InputState| {
            input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
        };
        if field.lost_focus() && ui.input_mut(escape) {
            let shown = self.results.is_some().then_some(&self.searched);
            let asked = self.searching.as_ref().map(|it| &it.query).or(shown);
            self.query = asked.cloned().unwrap_or_default();
        }
        if !clearing {
            return;
        }
        let inside = |right: f32, width: f32| {
            egui::Rect::from_min_max(
                egui::pos2(right - width, field.rect.top()),
                egui::pos2(right, field.rect.bottom()),
            )
        };
        let end = field.rect.right();
        if self.searching.is_some() {
            // À la place du mot : la réponse d'abord, l'effacer ensuite. Échap le fait toujours.
            ui.put(inside(end - 8.0, 16.0), egui::Spinner::new().size(14.0));
        } else if ui
            .put(inside(end - 6.0, 54.0), bare(ui, "Effacer"))
            .on_hover_text("Revenir au dossier")
            .clicked()
        {
            self.clear_search();
        }
    }

    /// Les gestes du message ouvert, au-dessus de lui : le ranger, et « Plus » pour le reste. On
    /// répond au pied du message.
    ///
    /// Ranger vise la ligne choisie, et ne disparaît donc pas pendant qu'elle s'ouvre : on range
    /// plusieurs messages de suite sans que le bouton bouge sous la souris.
    pub(super) fn message_actions(&mut self, ui: &mut egui::Ui) {
        if self.is_picking() {
            self.picking_actions(ui);
            return;
        }
        let (left, shown) = self.filing_buttons(ui, ACTION);
        let Some(message) = &self.message else {
            return;
        };
        let frozen = !self.acts_on_shown();
        // Rien à faire du message d'avant quand son volet est passé au suivant, ou à une erreur.
        let gone = self
            .behind
            .is_some_and(|since| since.elapsed() >= super::HANDOVER);
        if self.open_error.is_some() || (frozen && gone) {
            return;
        }
        let id = message.row.id;
        // « À tous » n'a de sens que s'il y a quelqu'un d'autre.
        let others = message.to.len() > 1;
        // Lu ou non lu, selon ce que la ligne affiche.
        let unread = self
            .visible()
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.unread)
            .filter(|_| self.markable_folder(id).is_some());
        let can_send = self.default_sender().is_some();
        // Dans une archive, la corbeille n'a pas de bouton ; elle a toujours sa touche.
        let mut filing = left;
        let role = self.folder().map_or("", |it| it.kind.as_str());
        if self.results.is_none() && matches!(role, "archive" | "junk") {
            filing.push(Goal::Trash);
        }
        let mut goal = None;
        let mut moving = false;
        let mut picking = false;
        let mut senders = false;
        let mut wanted = None;
        ui.add_enabled_ui(!frozen, |ui| {
            let more = drop_button(ui, "Plus", "Plus de gestes");
            if !shown {
                self.chooser(&more);
            }
            theme::menu(&more).show(|ui| {
                ui.set_min_width(230.0);
                ui.spacing_mut().interact_size.y = CONTROL;
                let mut entry = |ui: &mut egui::Ui, able: bool, label: &str, key, answer| {
                    if ui.add_enabled(able, keyed(label, key)).clicked() {
                        wanted = Some(answer);
                        ui.close();
                    }
                };
                entry(ui, can_send, "Répondre", REPLY_KEY, Answer::Sender);
                if others {
                    let label = "Répondre à tous";
                    entry(ui, can_send, label, EVERYONE_KEY, Answer::Everyone);
                }
                entry(ui, can_send, "Transférer", FORWARD_KEY, Answer::Forward);
                if let Some(unread) = unread {
                    let label = if unread {
                        "Marquer comme lu"
                    } else {
                        "Marquer comme non lu"
                    };
                    entry(ui, true, label, UNREAD_KEY, Answer::ToggleRead);
                }
                let label = "Voir tous les messages de cet expéditeur";
                let no_sender = self.no_sender();
                let button = ui
                    .add_enabled(no_sender.is_none(), keyed(label, SENDER_KEY))
                    .on_disabled_hover_text(no_sender.unwrap_or_default());
                if button.clicked() {
                    senders = true;
                    ui.close();
                }
                if !shown {
                    let why = self.refuses(None, id);
                    let button = ui
                        .add_enabled(why.is_none(), keyed("Déplacer", MOVE_KEY))
                        .on_disabled_hover_text(why.unwrap_or_default());
                    if button.clicked() {
                        moving = true;
                        ui.close();
                    }
                }
                for it in &filing {
                    let button = match it {
                        Goal::Trash => keyed("Corbeille", TRASH_KEY),
                        Goal::Archive => keyed("Archiver", super::moving::ARCHIVE_KEY),
                        _ => egui::Button::new("Remettre dans Réception"),
                    };
                    let why = self.refuses(Some(it), id);
                    let button = ui
                        .add_enabled(why.is_none(), button)
                        .on_disabled_hover_text(why.unwrap_or_default());
                    if button.clicked() {
                        goal = Some(it.clone());
                        ui.close();
                    }
                }
                ui.separator();
                let several = keyed("Choisir plusieurs messages", super::picking::PICK_KEY);
                if ui.add(several).clicked() {
                    picking = true;
                    ui.close();
                }
                ui.separator();
                if self.layout_choice(ui) {
                    ui.close();
                }
                if ui
                    .button("Voir la source")
                    .on_hover_text("Les octets du message, tels qu'ils sont")
                    .clicked()
                {
                    wanted = Some(Answer::Source);
                    ui.close();
                }
            });
        });
        if picking {
            self.ask_to_pick();
        }
        if senders {
            self.all_from_sender();
            return;
        }
        if moving {
            self.move_aimed(ui.ctx());
        }
        if let Some(goal) = goal {
            self.file_aimed(goal);
        }
        match wanted {
            Some(Answer::Sender) => self.start_reply(false),
            Some(Answer::Everyone) => self.start_reply(true),
            Some(Answer::Forward) => self.start_forward(),
            Some(Answer::Source) => {
                if let Some(message) = &self.message {
                    let title = elide(&message.row.subject, 48);
                    self.open_source(crate::worker::SourceOf::Message(id), title);
                }
            }
            Some(Answer::ToggleRead) => self.toggle_read(id),
            None => {}
        }
    }

    /// Les gestes de ce qu'on a choisi, et de quoi finir.
    fn picking_actions(&mut self, ui: &mut egui::Ui) {
        // Quatre boutons, à toute largeur : aucun n'a de menu où se replier.
        let room = (ui.available_width() - 4.0 * ui.spacing().item_spacing.x) / 4.0;
        let wide = room.clamp(48.0, ACTION);
        self.filing_buttons(ui, wide);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // Sous la même marge que le volet.
            if !self.narrow {
                ui.add_space(20.0 - EDGE);
            }
            let done = egui::Button::new("Terminé");
            let hint = with_key("Ne plus rien choisir", egui::Key::Escape);
            if ui
                .add_sized([wide.min(77.0), CONTROL], done)
                .on_hover_text(hint)
                .clicked()
            {
                self.stop_picking();
            }
            // Sans volet, rien d'autre ne dit combien il y en a hors de vue.
            if self.narrow {
                let count = super::plural(self.picked().len(), "choisi", "choisis");
                ui.add(egui::Label::new(egui::RichText::new(count).weak()).truncate());
            }
        });
    }

    /// Ce qui empêche le courrier d'arriver, au-dessus de la liste.
    fn problem_line(&mut self, ui: &mut egui::Ui) {
        // L'heure de la panne se note au premier dessin qui la voit, une seule fois.
        self.offline_since = match (&self.offline, self.offline_since) {
            (None, _) => None,
            (Some(_), None) => Some(crate::clock::now()),
            (Some(_), since) => since,
        };
        let since = self.offline_since.map(list_date);
        let found = crate::problem::gravest(
            since.as_deref(),
            &self.accounts,
            &self.details,
            &self.jobs,
            &self.names,
        );
        let Some(Problem { what, then, fix }) = found else {
            return;
        };
        let mut clicked = false;
        egui::Frame::NONE
            .inner_margin(egui::Margin {
                left: 28,
                right: 12,
                top: 5,
                bottom: 5,
            })
            .show(ui, |ui| {
                ui.spacing_mut().interact_size.y = CONTROL;
                ui.spacing_mut().button_padding.x = 14.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    let _ = ui
                        .colored_label(theme::warn(ui.ctx()), format!("⚠ {what}"))
                        .announced(&what, false);
                    let then = ui.label(then);
                    // Le détail technique au survol : il sert à qui cherche la panne.
                    if let Some(reason) = &self.offline {
                        then.on_hover_text(reason);
                    }
                    ui.add_space(11.0);
                    clicked = self.fix_button(ui, fix);
                });
            });
        ui.add(egui::Separator::default().spacing(1.0));
        if !clicked {
            return;
        }
        match fix {
            // Une réponse, quelle qu'elle soit, dit que le service est revenu.
            Fix::Retry => self.worker.ask(Request::Hello),
            Fix::Accounts => self.show_page(Tab::Accounts),
            Fix::Activity => self.show_page(Tab::Upkeep),
        }
    }

    /// Le bouton de la ligne. Un essai se voit : le bouton le dit tant qu'il court.
    fn fix_button(&mut self, ui: &mut egui::Ui, fix: Fix) -> bool {
        let now = ui.input(|input| input.time);
        let trying = self.retried.is_some_and(|at| now - at < RETRY);
        if fix != Fix::Retry || !trying {
            let clicked = ui.button(fix.label()).clicked();
            if clicked && fix == Fix::Retry {
                self.retried = Some(now);
            }
            return clicked;
        }
        ui.add_enabled(false, egui::Button::new("Essai en cours…"));
        let ctx = ui.ctx();
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        false
    }

    /// Une bonne nouvelle s'efface d'elle-même. Un échec attend d'avoir été lu, et « Annuler
    /// l'envoi » d'avoir servi.
    pub(super) fn fade_status(&mut self, ctx: &egui::Context) {
        self.fade(ctx);
        self.settle_tossed();
    }

    fn fade(&mut self, ctx: &egui::Context) {
        self.count_down(ctx);
        let passing = matches!(
            self.status,
            Some((theme::Tone::Done | theme::Tone::Info, _))
        );
        // Un brouillon gardé est aussi dans sa liste : sa phrase s'efface comme les autres. Celle d'un
        // brouillon jeté aussi, et il s'efface avec elle.
        let offered = self
            .offer
            .is_some_and(|it| !matches!(it, Offer::Draft { .. } | Offer::Tossed));
        let waited = self.cancellable.is_some()
            || self.leaving.is_some()
            || offered
            || self.moving.is_undoing();
        if !passing || waited {
            return;
        }
        let Some(said) = self.said_at else {
            return;
        };
        match FADE.checked_sub(said.elapsed()) {
            Some(left) => ctx.request_repaint_after(left),
            None => {
                self.status = None;
                self.offer = None;
            }
        }
    }

    /// Vrai si le bas de la fenêtre a quelque chose à dire. Vide, il ne se dessine pas.
    pub(super) fn has_status(&self) -> bool {
        self.status.is_some()
            || self.parts.saving() > 0
            || self.jobs.iter().any(|job| job.state == "running")
    }

    /// Le bas de la fenêtre : la dernière phrase, dans la couleur de ce qu'elle dit, et à droite
    /// la tâche de fond en cours.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let all = ui.available_rect_before_wrap();
        let left = if self.narrow { 20.0 } else { 28.0 };
        let inside = egui::Rect::from_min_max(
            egui::pos2(all.left() + left, all.top()),
            egui::pos2(all.right() - EDGE, all.bottom()),
        );
        let mut to_activity = false;
        strip(ui, inside, |ui| {
            // La tâche d'abord, à droite : la phrase prend ce qui reste et se coupe.
            let right = egui::Layout::right_to_left(egui::Align::Center);
            ui.with_layout(right, |ui| {
                to_activity = self.running_job(ui);
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    self.sentence(ui);
                });
            });
        });
        if to_activity {
            self.show_page(Tab::Upkeep);
        }
    }

    /// La tâche en cours, de droite à gauche. Vrai quand on veut la voir.
    fn running_job(&self, ui: &mut egui::Ui) -> bool {
        let mut clicked = false;
        if let Some(job) = self.jobs.iter().find(|job| job.state == "running") {
            match job.fraction {
                Some(fraction) => {
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .desired_width(super::STATUS_PROGRESS)
                            .show_percentage(),
                    );
                }
                None => {
                    ui.spinner();
                }
            }
            clicked = ui
                .add(theme::quiet(ui, job_label(job), true))
                .on_hover_text("Voir l'activité")
                .clicked();
        }
        // Ici et pas seulement sur le bouton de la pièce : on a pu quitter son message.
        match self.parts.saving() {
            0 => {}
            1 => {
                ui.weak("Enregistrement…");
            }
            many => {
                ui.weak(format!("Enregistrement de {many} pièces…"));
            }
        }
        clicked
    }

    fn sentence(&mut self, ui: &mut egui::Ui) {
        let Some((tone, text)) = self.status.clone() else {
            return;
        };
        let mark = match tone {
            theme::Tone::Failed => "✖ ",
            theme::Tone::Attention => "⚠ ",
            theme::Tone::Done | theme::Tone::Info => "",
        };
        // La place des boutons d'abord : une phrase longue les poussait hors de la fenêtre.
        let room = if self.cancellable.is_some() {
            180.0
        } else if self.offer.is_some() {
            130.0
        } else {
            40.0
        };
        let font = egui::FontId::proportional(theme::BODY_SIZE);
        let said = format!("{mark}{text}");
        // Une bonne nouvelle se lit comme le reste : la couleur est pour ce qui demande quelque chose.
        let color = match tone {
            theme::Tone::Done | theme::Tone::Info => ui.visuals().text_color(),
            theme::Tone::Attention | theme::Tone::Failed => tone.color(ui.ctx()),
        };
        let shown = super::rows::cut(ui, &said, font, color, ui.available_width() - room);
        let _ = ui
            .add(egui::Label::new(shown))
            .on_hover_text(&text)
            .announced(&text, tone == theme::Tone::Failed);
        if let Some(id) = self.cancellable
            && ui
                .button("Annuler l'envoi")
                .on_hover_text(
                    "Retire le message de la file. Ne marche que tant que le facteur ne l'a pas \
                     pris.",
                )
                .clicked()
        {
            // La ligne ne décide de rien : elle demande, et c'est le store qui tranche. Le bouton
            // disparaît tout de suite pour qu'un second clic ne parte pas pendant que le premier
            // voyage.
            self.cancellable = None;
            self.flight.cancel();
            self.worker.ask(Request::Cancel { id });
        }
        match self.offer {
            Some(Offer::Undo { gesture, hold }) => {
                let hint = if hold > 0 {
                    format!(
                        "Ctrl Z. Le fournisseur n'en saura rien avant {hold} s ; après, le message est ramené."
                    )
                } else {
                    "Ctrl Z. Le message est ramené.".to_owned()
                };
                if ui.button("Annuler").on_hover_text(hint).clicked() {
                    self.undo(Some(gesture));
                }
            }
            Some(Offer::Attention) if ui.button("Voir").clicked() => {
                self.offer = None;
                self.status = None;
                self.show_page(Tab::Upkeep);
            }
            Some(Offer::Outbox) if ui.button("Voir").clicked() => {
                self.offer = None;
                self.status = None;
                self.show_view(View::Outbox);
            }
            Some(Offer::Draft { id, under }) if ui.button("Reprendre").clicked() => {
                self.resume(id, under);
            }
            Some(Offer::Thrown) if ui.button("Annuler").clicked() => self.take_back(),
            Some(Offer::Tossed)
                if ui
                    .button("Annuler")
                    .on_hover_text("Ctrl Z. Le brouillon revient dans la liste.")
                    .clicked() =>
            {
                self.keep_tossed();
            }
            Some(
                Offer::Attention
                | Offer::Outbox
                | Offer::Draft { .. }
                | Offer::Thrown
                | Offer::Tossed,
            )
            | None => {}
        }
        if ui
            .add(theme::quiet(ui, "×", false))
            .named("Effacer ce message")
            .on_hover_text("Effacer ce message")
            .clicked()
        {
            self.status = None;
            self.cancellable = None;
            self.offer = None;
        }
    }

    /// Demande une fois ce que la page des comptes sait : lequel n'a plus de quoi s'ouvrir. Après
    /// le premier écran, et seulement là où les comptes se règlent.
    pub(super) fn ask_details_once(&mut self) {
        let here = !self.worker.is_remote() && self.bench == crate::Bench::None && !self.capturing;
        if here && self.bootstrapped && !self.details_asked {
            self.details_asked = true;
            self.worker.ask(Request::AccountsDetail);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use mailapi::dto;

    use super::super::answers::Played;
    use super::super::tests::{press, reading};
    use super::*;
    use crate::settle::tests::{Screen, click, click_through, place, settled};
    use crate::worker::{Reply, Worker};

    /// Une fenêtre de cette taille, posée.
    fn window(
        shell: &mut Shell,
        ctx: &egui::Context,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Pos2)> {
        let mut texts = Vec::new();
        let mut events = Some(events);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                events: events.take().unwrap_or_default(),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                shell.panes(ui);
                shell.keyboard(ui.ctx());
            });
            texts = crate::settle::tests::texts_of(&output);
            output.drop_without_applying_deltas();
        }
        let clash = texts.iter().find(|it| it.0.contains(" use of "));
        assert!(clash.is_none(), "identifiant en double : {clash:?}");
        texts
    }

    /// Les panneaux n'ont pas de cadre : sans fond commun, la fenêtre est transparente.
    #[test]
    fn the_whole_window_has_a_background() {
        let mut shell = reading();
        let ctx = egui::Context::default();
        let whole = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1_280.0, 800.0));
        let input = egui::RawInput {
            screen_rect: Some(whole),
            ..egui::RawInput::default()
        };
        let output = ctx.run_ui(input, |ui| shell.panes(ui));
        let fill = ctx.global_style().visuals.panel_fill;
        let painted = output.shapes.iter().any(|it| {
            matches!(&it.shape, egui::Shape::Rect(it) if it.fill == fill && it.rect.contains_rect(whole))
        });
        output.drop_without_applying_deltas();
        assert!(painted);
    }

    fn says(texts: &[(String, egui::Pos2)], label: &str) -> bool {
        texts.iter().any(|it| it.0 == label)
    }

    fn many_rows(shell: &mut Shell, count: i64) {
        let row = shell.message.as_ref().unwrap().row.clone();
        shell.rows = (1..=count)
            .map(|id| dto::Row {
                id,
                subject: format!("Sujet {id}"),
                ..row.clone()
            })
            .collect();
        shell.folders = vec![dto::Folder {
            id: 4,
            account: "compte-a".to_owned(),
            account_id: Some(1),
            path: "INBOX".to_owned(),
            kind: "inbox".to_owned(),
            total: count as u64,
            unread: 0,
        }];
        shell.current = Some(4);
        shell.exhausted = true;
    }

    const WIDE: egui::Vec2 = egui::vec2(1280.0, 800.0);
    const SMALL: egui::Vec2 = egui::vec2(800.0, 500.0);

    /// À toute largeur, chaque zone a sa place, et les gestes du message la leur.
    #[test]
    fn the_zones_never_overlap() {
        for width in [1060.0_f32, 1100.0, 1280.0, 1600.0, 2400.0] {
            for side in [0.0, 188.0, 900.0] {
                for list in [None, Some(100.0), Some(524.0), Some(3000.0)] {
                    let it = Zones::of(width, side, list);
                    assert!(!it.narrow);
                    assert!(it.side >= SIDE_MIN && it.list >= LIST_MIN, "{it:?}");
                    let reader = width - it.side - it.list;
                    assert!(reader >= READER_MIN - 0.5, "{width} : {it:?}");
                }
            }
        }
        assert!(Zones::of(1059.0, 188.0, None).narrow);
        let usual = Zones::of(1280.0, SIDE_DEFAULT, None);
        assert_eq!((usual.side, usual.list), (188.0, 524.0));
        let needs = |buttons: f32| buttons * (ACTION + GAP) + 72.0 + READER_EDGE + EDGE;
        assert!(needs(3.0) <= READER_ROOM && needs(2.0) <= READER_MIN);
    }

    /// L'accueil n'a pas de volet vide ; ouvrir en ajoute un sans bouger la liste.
    /// Un nom qui se lit comme une autre adresse ne se voit nulle part où l'on choisit à qui l'on
    /// répond : ni la liste, ni l'en-tête, ni le pied.
    #[test]
    fn a_deceptive_sender_is_named_by_its_address_everywhere() {
        const REAL: &str = "relance@colis-perdu.invalid";
        let said = |name: &str, reply_to: &[&str]| {
            let mut shell = reading();
            let message = shell.message.as_mut().unwrap();
            message.row.from = REAL.to_owned();
            message.row.from_name = Some(name.to_owned());
            message.reply_to = reply_to.iter().map(|it| (*it).to_owned()).collect();
            many_rows(&mut shell, 1);
            let ctx = egui::Context::default();
            let texts = window(&mut shell, &ctx, WIDE, Vec::new());
            let all: String = texts.into_iter().map(|it| it.0 + "\n").collect();
            all
        };
        for name in [
            "conseiller@banque.invalid",
            "conseiller＠banque.invalid",
            "\"conseiller @ banque.invalid\"",
        ] {
            let all = said(name, &[]);
            assert!(!all.contains("banque"), "{name} : {all}");
            assert!(all.contains(&format!("Répondre à {REAL}…")), "{all}");
            // La liste, l'en-tête, et le pied.
            assert!(all.matches(REAL).count() >= 3, "{all}");
        }
        // Le contrôle : un nom ordinaire reste, aux mêmes endroits.
        let all = said("Service relance", &[]);
        assert!(all.contains("Répondre à Service relance…"), "{all}");
        assert!(all.matches("Service relance").count() >= 3, "{all}");
        // `Reply-To` : l'adresse seule, au pied et dans l'avertissement.
        let to = "\"conseiller@banque.invalid\" <autre@ailleurs.invalid>";
        let all = said("Service relance", &[to]);
        assert!(!all.contains("banque"), "{all}");
        assert!(all.contains("Répondre à autre@ailleurs.invalid…"), "{all}");
        assert!(all.contains("Les réponses iront à autre@ailleurs.invalid"));
        // L'expéditeur d'abord ne cache pas l'autre.
        let all = said("Service relance", &[REAL, to]);
        let foot = "Répondre à autre@ailleurs.invalid et une autre adresse…";
        assert!(all.contains(foot), "{all}");
    }

    #[test]
    fn opening_a_message_adds_a_pane_and_moves_no_row() {
        let ctx = egui::Context::default();
        let mut shell = reading();
        many_rows(&mut shell, 8);
        let (message, selected) = (shell.message.take(), shell.selected.take());
        let home = window(&mut shell, &ctx, WIDE, Vec::new());
        assert!(!says(&home, "Archiver") && !says(&home, "Aucun message ouvert."));
        shell.message = message;
        shell.selected = selected;
        let open = window(&mut shell, &ctx, WIDE, Vec::new());
        assert!(says(&open, "Archiver"));
        for label in ["Sujet 1", "Sujet 8", "Écrire"] {
            assert_eq!(place(&home, label), place(&open, label), "{label}");
        }
        // Le message est à droite de la liste, ses gestes au-dessus, et la réponse à son pied.
        assert!(place(&open, "Archiver").x > SIDE_DEFAULT + LIST_DEFAULT);
        let foot = place(&open, "Répondre à a@exemple.fr…");
        assert!(foot.x > SIDE_DEFAULT + LIST_DEFAULT && foot.y > WIDE.y - FOOT);
        // Et Échap rend la largeur.
        press(&mut shell, egui::Key::Escape);
        assert!(shell.selected.is_none() && shell.message.is_none());
        let closed = window(&mut shell, &ctx, WIDE, Vec::new());
        assert!(!says(&closed, "Archiver"));
    }

    /// Le défilement est retenu sous un identifiant : changer de panneau le perdait.
    #[test]
    fn opening_a_message_keeps_the_scroll() {
        let ctx = egui::Context::default();
        let mut shell = reading();
        many_rows(&mut shell, 300);
        let (message, selected) = (shell.message.take(), shell.selected.take());
        shell.reveal = Some(150);
        let before = window(&mut shell, &ctx, WIDE, Vec::new());
        assert!(says(&before, "Sujet 150") && !says(&before, "Sujet 1"));
        shell.message = message;
        shell.selected = selected;
        let after = window(&mut shell, &ctx, WIDE, Vec::new());
        assert_eq!(place(&before, "Sujet 150"), place(&after, "Sujet 150"));
    }

    #[test]
    fn a_small_window_shows_one_zone_at_a_time() {
        let ctx = egui::Context::default();
        let mut shell = reading();
        many_rows(&mut shell, 3);
        // Elle rétrécit pendant qu'on lit : le message reste.
        window(&mut shell, &ctx, WIDE, Vec::new());
        let texts = window(&mut shell, &ctx, SMALL, Vec::new());
        assert!(says(&texts, "Archiver") && !says(&texts, "Sujet 2"));
        let back = place(&texts, "‹ Retour à la liste");
        let texts = window(&mut shell, &ctx, SMALL, click(back));
        assert!(says(&texts, "Sujet 2") && !says(&texts, "Archiver"));
        assert!(says(&texts, "Écrire") && !says(&texts, "Envoyés"));
        // La colonne s'ouvre de son bouton, avec « Paramètres ».
        let at = texts
            .iter()
            .find(|it| it.0.trim_end() == "Réception")
            .unwrap()
            .1;
        let texts = window(&mut shell, &ctx, SMALL, click(at));
        let menu = place(&texts, "Paramètres");
        let texts = window(&mut shell, &ctx, SMALL, click(menu));
        // La page prend toute la fenêtre, la colonne s'est refermée.
        assert!(!says(&texts, "Sujet 2") && shell.settings.is_none());
        let texts = window(&mut shell, &ctx, SMALL, Vec::new());
        assert!(says(&texts, "Taille du texte") && !says(&texts, "Envoyés"));
        let at = place(&texts, "Comptes");
        window(&mut shell, &ctx, SMALL, click(at));
        assert!(shell.settings.is_some());
    }

    #[test]
    fn the_message_keeps_every_gesture_and_a_frozen_one_does_nothing() {
        let mut it = Played::new();
        let mut screen = Screen::new();
        let texts = settled(&mut screen, |ui| it.shell.message_actions(ui));
        for label in ["Archiver", "Corbeille", "Déplacer", "Plus"] {
            assert!(
                texts.iter().any(|it| it.0.trim_end() == label),
                "{label} : {texts:?}"
            );
        }
        let more = texts.iter().find(|it| it.0.trim_end() == "Plus").unwrap();
        screen.frame(0.1, click(more.1), |ui| it.shell.message_actions(ui));
        let texts = settled(&mut screen, |ui| it.shell.message_actions(ui));
        for label in [
            "Répondre",
            "Répondre à tous",
            "Transférer",
            "Voir la source",
        ] {
            assert!(says(&texts, label), "{label} : {texts:?}");
        }
        assert!(it.take().is_empty() && it.shell.compose.is_none());
        // Un autre s'ouvre : l'ancien ne se répond plus.
        let label = "Répondre à a@exemple.fr…";
        it.shell.selected = Some(2);
        let texts = settled(&mut Screen::new(), |ui| it.shell.reading_zone(ui));
        assert!(!says(&texts, label));
        it.shell.selected = Some(1);
        click_through(&mut Screen::new(), &[label], |ui| it.shell.reading_zone(ui));
        assert!(it.shell.compose.is_some(), "le contrôle");
    }

    #[test]
    fn an_outage_is_said_above_the_list_and_retried_on_a_click() {
        let mut it = Played::new();
        let ctx = egui::Context::default();
        let texts = window(&mut it.shell, &ctx, WIDE, Vec::new());
        assert!(!says(&texts, "Réessayer"));
        it.shell.offline = Some("connexion refusée".to_owned());
        let texts = window(&mut it.shell, &ctx, WIDE, Vec::new());
        assert!(
            texts
                .iter()
                .any(|it| it.0.starts_with("⚠ Hors ligne depuis"))
        );
        assert!(it.take().is_empty(), "rien ne part sans clic");
        let at = place(&texts, "Réessayer");
        window(&mut it.shell, &ctx, WIDE, click(at));
        let asked = it.take();
        assert!(matches!(asked.as_slice(), [Request::Hello]), "{asked:?}");
        // Il répond : la ligne s'en va.
        it.say(Reply::Hello(hello()));
        let texts = window(&mut it.shell, &ctx, WIDE, Vec::new());
        assert!(!texts.iter().any(|it| it.0.contains("Hors ligne")));
        assert!(it.shell.offline_since.is_none());
    }

    pub fn hello() -> dto::Hello {
        dto::Hello {
            server: "mailcore".to_owned(),
            version: String::new(),
            protocol: mailapi::PROTOCOL,
            search_available: true,
            search_opening: false,
            search_upgrading: false,
            revision: String::new(),
            messages: 0,
            semantic: None,
            search_features: Vec::new(),
        }
    }

    /// L'index se refait : la recherche répond, et le champ dit qu'elle ira mieux.
    #[test]
    fn the_search_field_says_when_the_search_is_getting_better() {
        for upgrading in [true, false] {
            let mut it = Played::new();
            it.say(Reply::Hello(dto::Hello {
                search_upgrading: upgrading,
                ..hello()
            }));
            let texts = window(&mut it.shell, &egui::Context::default(), WIDE, Vec::new());
            let said = says(&texts, "Rechercher (amélioration en cours)");
            assert_eq!(said, upgrading, "{texts:?}");
            assert_eq!(says(&texts, "Rechercher"), !upgrading, "{texts:?}");
        }
    }

    #[test]
    fn an_account_without_its_password_leads_to_the_accounts() {
        let mut it = Played::new();
        it.say(Reply::AccountsDetail(vec![
            crate::settings::AccountDetail {
                id: 1,
                name: "compte-a".to_owned(),
                server: String::new(),
                username: String::new(),
                security: String::new(),
                auth: "password".to_owned(),
                secret: false,
                submission: None,
                enabled: true,
            },
        ]));
        let ctx = egui::Context::default();
        let texts = window(&mut it.shell, &ctx, WIDE, Vec::new());
        assert!(says(&texts, "⚠ compte-a : mot de passe manquant."));
        assert!(it.shell.settings.is_none(), "ouverts sans clic");
        let at = place(&texts, "Corriger");
        window(&mut it.shell, &ctx, WIDE, click(at));
        assert!(it.shell.settings.is_some());
    }

    /// Une fois, après le premier écran, et jamais à distance.
    #[test]
    fn the_accounts_are_asked_about_once_and_only_here() {
        let mut it = Played::new();
        let count = |it: &Played| {
            let asked = it.take();
            asked
                .iter()
                .filter(|it| matches!(it, Request::AccountsDetail))
                .count()
        };
        it.shell.ask_details_once();
        assert_eq!(count(&it), 0, "avant le premier écran");
        it.shell.bootstrapped = true;
        for _ in 0..3 {
            it.shell.ask_details_once();
        }
        assert_eq!(count(&it), 1);
        let mut far = reading();
        far.worker = Worker::far();
        far.bootstrapped = true;
        far.ask_details_once();
        assert!(!far.details_asked);
    }

    #[test]
    fn the_bottom_is_empty_until_there_is_something_to_say() {
        let mut shell = reading();
        let ctx = egui::Context::default();
        assert!(!shell.has_status());
        let long_ago = std::time::Instant::now().checked_sub(FADE * 2).unwrap();
        for (tone, stays) in [
            (theme::Tone::Done, false),
            (theme::Tone::Info, false),
            (theme::Tone::Attention, true),
            (theme::Tone::Failed, true),
        ] {
            shell.say(tone, "Une phrase.");
            shell.fade_status(&ctx);
            assert!(shell.has_status(), "tout de suite");
            shell.said_at = Some(long_ago);
            shell.fade_status(&ctx);
            assert_eq!(shell.has_status(), stays);
        }
        // Tant que l'envoi peut s'annuler, la phrase reste.
        shell.say(theme::Tone::Done, "Message en file.");
        shell.cancellable = Some(3);
        shell.said_at = Some(long_ago);
        shell.fade_status(&ctx);
        let texts = window(&mut shell, &ctx, SMALL, Vec::new());
        assert!(says(&texts, "Annuler l'envoi"));
    }
}
