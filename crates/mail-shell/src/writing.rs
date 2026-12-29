//! Écrire : sous le message auquel on répond, ou dans le volet pour le reste.
//!
//! ## Une fenêtre de moins, et ce que la sienne garantissait
//!
//! La rédaction avait sa fenêtre du système. Fermer la croix rangeait un brouillon ; ici, c'est
//! Échap, ou un clic ailleurs. **Rien de tapé ne se perd dans aucun des cas**, et la phrase du bas
//! le dit une fois que le service l'a confirmé, avec de quoi reprendre.
//!
//! ## Le numéro reste
//!
//! Chaque rédaction garde le numéro que sa fenêtre avait (`crate::drafting`) : une réponse du
//! service revient à celle qui l'a demandée, qu'elle soit à l'écran, laissée pendant qu'une pièce
//! arrive, ou jetée et encore récupérable.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use camino::Utf8PathBuf;
use mailapi::sender::honest_name;
use mailapi::{dto, human};
use mailcore::addresses;

use super::column::drop_button;
use super::moving::Offer;
use super::panes::{CONTROL, bare};
use super::{
    ADDRESS_MAX, ANSWERS_READ, BODY_TEXT, Field, Pending, SEND_KEY, SIGNATURE_PREVIEW, Shell, View,
    answers_elsewhere, elide, elide_address, insertable, is_a_crowd, last_fragment, own_address,
    replace_last, rows, signature_preview,
};
use crate::spoken::Spoken as _;
use crate::theme::{self, Tone};
use crate::worker::{Compose, Request};

/// La plus longue adresse reprise dans une réponse : au-delà, l'envoi la refuse (`mailsmtp::compose`).
const LONGEST_ADDRESS: usize = 320;

/// À qui part une réponse, et ce qu'il faut en dire au-dessus d'elle.
///
/// **Une adresse ne se coupe jamais** : coupée, c'est celle de quelqu'un d'autre. Celles qu'on ne
/// reprend pas, démesurées ou après les [`ANSWERS_READ`] premières que l'en-tête du message lit aussi,
/// restent dehors, et c'est dit.
pub(super) fn answer_to(message: &dto::Message) -> (Vec<String>, Option<String>) {
    let from = &message.row.from;
    let fits = |it: &str| it.len() <= LONGEST_ADDRESS;
    if !answers_elsewhere(message) {
        if !fits(from) {
            let said = "L'adresse de l'expéditeur est trop longue pour lui répondre : elle n'est pas \
                        reprise.";
            return (Vec::new(), Some(said.to_owned()));
        }
        let name = message.row.from_name.as_deref();
        let name = name.map(|it| rows::start(it, rows::LONGEST));
        return (vec![addresses::write(name.as_deref(), from)], None);
    }
    let asked = &message.reply_to[..message.reply_to.len().min(ANSWERS_READ)];
    // Sans le nom que le message y met : l'écran doit montrer où part la réponse.
    let mut to = Compose::recipients(&asked.join(", "));
    let read = to.len();
    to.retain(|it| fits(it));
    let from = elide_address(from, ADDRESS_MAX);
    let left_out = to.len() < read || asked.len() < message.reply_to.len();
    let notice = match (to.is_empty(), left_out) {
        (true, _) => format!(
            "Ce message demande que la réponse n'aille pas à son expéditeur ({from}), mais il ne \
             donne pas d'adresse utilisable : à vous de choisir."
        ),
        (false, true) => format!(
            "Ce message demande que la réponse aille à ces adresses, et non à son expéditeur \
             ({from}). Il en demande d'autres, trop nombreuses ou trop longues : elles ne sont pas \
             reprises."
        ),
        (false, false) => format!(
            "Ce message demande que la réponse aille à cette adresse, qui n'est pas celle de son \
             expéditeur ({from})."
        ),
    };
    (to, Some(notice))
}

/// La colonne des étiquettes, et ce qu'il lui faut quand « Copie cachée » y est.
const LABEL: f32 = 52.0;
const LABEL_WIDE: f32 = 92.0;
/// Une ligne sous le corps : la signature, une pièce.
const LINE: f32 = 24.0;
/// Ce que demande au moins, sous ce qui manque, le reste de ce qui défile : le bouton qui tranche et
/// le corps.
const UNDER_MISSING: f32 = CONTROL + LEAST_BODY + 5.0;
/// La place de « Retirer », au bout d'une pièce.
const REMOVE: f32 = 90.0;
/// Combien de pièces se voient sans défiler.
const PIECES: usize = 3;
/// En dessous, le corps défile avec le reste plutôt que de disparaître.
const LEAST_BODY: f32 = 60.0;
/// Le blanc entre le trait et le texte.
const ABOVE_TEXT: f32 = 6.0;
/// Sous cette hauteur, un message et sa réponse ne tiennent pas ensemble.
const SHARED: f32 = 460.0;
/// Le bord du cadre où l'on écrit.
const EDGE: f32 = 20.0;

/// Le sélecteur du système n'est branché que là où il s'ouvre depuis un fil ordinaire.
const CAN_PICK: bool = cfg!(windows);

/// Ce qui entoure la rédaction ouverte.
#[derive(Default)]
pub(super) struct Writing {
    /// La rédaction telle qu'elle s'est ouverte : la quitter sans y toucher ne range rien.
    fresh: Option<Compose>,
    /// Quittées pendant qu'une pièce arrivait : elles se rangent avec elle.
    waiting: Vec<Compose>,
    /// La dernière jetée, tant qu'« Annuler » la propose.
    thrown: Option<Compose>,
    /// Celui qu'on a jeté dans la liste, pas encore effacé, et la rédaction où il était ouvert.
    tossed: Option<(dto::Draft, Option<u64>)>,
    /// Quittées sans rien à garder : leurs pièces en route n'intéressent plus personne.
    dropped: HashSet<u64>,
    /// La dernière quittée, et le message sous lequel elle était : la phrase attend le service.
    left: Option<(u64, Option<i64>)>,
    /// Un brouillon repris reprend sa place, sous ce message.
    place: Option<(i64, i64)>,
    /// La proposition d'adresse choisie aux flèches, et la réponse du carnet qu'elle suit.
    proposed: Option<(u64, usize)>,
    /// « Retour » dans l'éditeur de signature.
    back: bool,
    /// Le sélecteur de fichiers ouvert, et la rédaction qui l'a demandé.
    picking: Option<(u64, Receiver<Vec<std::path::PathBuf>>)>,
}

impl Writing {
    /// Des rédactions quittées attendent encore leurs pièces.
    pub(super) fn is_waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// Le brouillon ouvert vient d'être jeté dans la liste : le quitter doit le ranger de nouveau.
    pub(super) fn forget_fresh(&mut self) {
        self.fresh = None;
    }
}

/// Demande des fichiers à l'utilisateur. **Bloque** : jamais sur le fil de l'interface.
#[cfg(all(windows, not(test)))]
fn ask_files() -> Vec<std::path::PathBuf> {
    rfd::FileDialog::new()
        .set_title("Joindre un fichier")
        .pick_files()
        .unwrap_or_default()
}

/// Ailleurs, on dépose le fichier ; et un test n'ouvre pas de fenêtre.
#[cfg(not(all(windows, not(test))))]
fn ask_files() -> Vec<std::path::PathBuf> {
    Vec::new()
}

/// Une étiquette et son champ, sur une ligne.
fn line<T>(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    field: impl FnOnce(&mut egui::Ui) -> T,
) -> T {
    let left = egui::Layout::left_to_right(egui::Align::Center);
    let size = egui::vec2(ui.available_width(), CONTROL);
    ui.allocate_ui_with_layout(size, left, |ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.allocate_ui_with_layout(egui::vec2(width, CONTROL), left, |ui| {
            ui.set_min_width(width);
            ui.weak(label);
        });
        field(ui)
    })
    .inner
}

/// L'identifiant d'une rédaction, et de ses champs d'adresses : les touches se prennent avant eux.
fn compose_id(window: u64) -> egui::Id {
    egui::Id::new(("rédaction", window))
}

fn address_id(compose: egui::Id, field: Field) -> egui::Id {
    compose.with(match field {
        Field::To => "à",
        Field::Cc => "copie",
        Field::Bcc => "copie cachée",
    })
}

/// Pose le curseur de ce champ avant ce caractère.
fn put_cursor(ui: &egui::Ui, field: egui::Id, at: usize) {
    let mut state = egui::widgets::text_edit::TextEditState::default();
    let at = egui::text::CCursorRange::one(egui::text::CCursor::new(at));
    state.cursor.set_char_range(Some(at));
    state.store(ui.ctx(), field);
}

/// Un champ d'une ligne sans cadre : celui de la rédaction entoure tout.
fn plain(text: &mut String, ink: egui::Color32) -> egui::TextEdit<'_> {
    egui::TextEdit::singleline(text)
        .text_color(ink)
        .frame(egui::Frame::NONE)
        .margin(egui::Margin::ZERO)
        .vertical_align(egui::Align::Center)
        .desired_width(f32::INFINITY)
}

/// Qui se lit dans un champ d'adresses : le nom, ou l'adresse quand il n'y en a pas. Un nom qui
/// ressemble à une adresse s'efface devant la vraie.
fn person(mailbox: &str) -> (bool, String) {
    let (name, address) = addresses::one(mailbox);
    match honest_name(name.as_deref(), &address) {
        Some(name) => (true, name.to_owned()),
        None => (false, address),
    }
}

/// Un champ d'adresses. Hors de la main, il montre les noms, et les adresses au survol ; un clic ou
/// Tab rend le texte entier à corriger.
fn people(
    ui: &mut egui::Ui,
    id: egui::Id,
    text: &mut String,
    ink: egui::Color32,
    (name, hint): (&str, &str),
) -> egui::Response {
    let boxes = addresses::split(text);
    let shown: Vec<(bool, String)> = boxes.iter().map(|it| person(it)).collect();
    if ui.memory(|it| it.has_focus(id)) || !shown.iter().any(|it| it.0) {
        let field = plain(text, ink).id(id).hint_text(hint.to_owned());
        return ui.add(field).named(name);
    }
    let size = egui::vec2(ui.available_width(), CONTROL);
    let rect = ui.allocate_exact_size(size, egui::Sense::hover()).0;
    let response = ui.interact(rect, id, egui::Sense::click());
    let names: Vec<String> = shown.into_iter().map(|it| it.1).collect();
    let names = names.join(", ");
    let enabled = ui.is_enabled();
    response.widget_info(|| {
        let mut info = egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, enabled, name);
        info.current_text_value = Some(text.clone());
        info
    });
    let font = egui::FontId::proportional(theme::BODY_SIZE);
    let names = super::rows::cut(ui, &names, font, ink, rect.width());
    super::rows::put(ui, rect, rect.left(), names, ink);
    if response.clicked() {
        response.request_focus();
    }
    let boxes: Vec<&str> = boxes.iter().map(|it| it.trim()).collect();
    response
        .on_hover_cursor(egui::CursorIcon::Text)
        .on_hover_text(boxes.join("\n"))
}

/// Le geste discret du bas.
const THROW: &str = "Jeter le brouillon";

/// Ce qui est sous le corps, mesuré avant de le poser : le corps prend le reste.
struct Below {
    /// La signature et la phrase tiennent sur une ligne.
    together: bool,
    /// La hauteur de la phrase, quand elle a la sienne.
    said: f32,
    /// « Jeter le brouillon » tient au bout des boutons.
    beside: bool,
    /// Le blanc entre deux lignes.
    gap: f32,
}

impl Below {
    fn of(ui: &egui::Ui, signs: Option<&str>, said: Option<&(bool, String)>, room: f32) -> Self {
        let galley = |text: &str, width: f32| {
            let font = egui::TextStyle::Body.resolve(ui.style());
            let ink = ui.visuals().text_color();
            ui.painter()
                .layout(text.to_owned(), font, ink, width)
                .size()
        };
        let wide = |text: &str| galley(text, f32::INFINITY).x;
        // La case, et l'attente qui tourne : la place d'un signe chacune.
        let sign = signs.map_or(0.0, |it| wide(it) + 36.0);
        let turning = said.map_or(0.0, |it| if it.0 { 32.0 } else { 0.0 });
        let text = said.map_or(0.0, |it| wide(&it.1));
        let together = signs.is_none() || said.is_none() || sign + turning + text <= room;
        let alone = said.map_or(0.0, |it| galley(&it.1, room - turning).y);
        let buttons = ["Envoyer", "Joindre un fichier", "Plus", THROW];
        let buttons: f32 = buttons.iter().map(|it| wide(it) + 36.0).sum();
        Self {
            // Sans signature, une phrase plus large que le volet a aussi sa hauteur.
            together: together && alone <= LINE,
            said: alone.max(LINE),
            beside: buttons <= room,
            gap: ui.spacing().item_spacing.y,
        }
    }

    fn height(&self) -> f32 {
        let said = if self.together {
            0.0
        } else {
            self.said + self.gap
        };
        let throw = if self.beside { 0.0 } else { LINE + self.gap };
        LINE + said + 8.0 + CONTROL + throw + 3.0 * self.gap
    }
}

/// Combien de lignes remplissent cette hauteur, et le blanc qui reste dessous : le clic dans le vide
/// place le curseur. La hauteur d'une ligne est celle de la police ; supposée, le corps dépassait sa
/// place, une barre défilait sur rien et la signature sortait de la vue.
fn filling(ui: &egui::Ui, height: f32) -> (usize, i8) {
    let font = egui::FontId::proportional(BODY_TEXT);
    let row = ui.fonts_mut(|it| it.row_height(&font)) + ui.spacing().extra_text_line_spacing;
    let rows = (height / row).floor().max(1.0);
    // Moins d'une ligne : les deux conversions tiennent.
    (rows as usize, (height - rows * row).max(0.0) as i8)
}

/// Ce qui manque, en rouge. Une longue liste défile : le bouton qui tranche reste en vue.
fn missing_list(ui: &mut egui::Ui, missing: &[String], most: f32) {
    let list = egui::ScrollArea::vertical()
        .id_salt("manque")
        .max_height(most);
    list.show(ui, |ui| {
        for missing in missing {
            let text = if missing == dto::PARTLY_READ {
                "Message relu en partie : relisez le texte, l'objet, les destinataires et les pièces."
                    .to_owned()
            } else {
                format!("Pièce non jointe : {missing}")
            };
            let text = egui::RichText::new(text).color(theme::error(ui.ctx()));
            ui.add(egui::Label::new(text).wrap());
        }
    });
}

/// Un message relu en partie, sans pièce à nommer : il n'y a rien « sans » quoi continuer.
const CHECKED: &str = "J'ai vérifié";

/// Le bouton qui laisse partir un message auquel il manquait quelque chose.
fn checked(missing: &[String]) -> &'static str {
    if missing.iter().all(|it| it == dto::PARTLY_READ) {
        CHECKED
    } else {
        "Continuer sans"
    }
}

impl Shell {
    /// Ouvre cette rédaction à la place de celle qui l'est. Celle-là se range.
    pub(super) fn open_compose(&mut self, next: Compose) {
        self.park_compose();
        self.writing.fresh = Some(next.clone());
        self.put_on_screen(next);
    }

    /// Remet à l'écran une rédaction dont le service n'a pas le contenu : la quitter la range.
    pub(super) fn put_on_screen(&mut self, next: Compose) {
        self.stop_picking();
        self.compose = Some(next);
        self.reader_front = true;
    }

    /// La rédaction ouverte n'a rien de plus que ce qu'elle avait en s'ouvrant.
    pub(super) fn is_as_opened(&self, it: &Compose) -> bool {
        let fresh = self.writing.fresh.as_ref();
        fresh.is_some_and(|fresh| fresh.says_the_same(it))
    }

    /// Range la rédaction ouverte parmi les brouillons, avant de la remplacer ou de la quitter.
    ///
    /// Une réponse ouverte et quittée sans y toucher ne laisse rien : elle porte déjà la citation,
    /// et chaque « R » de trop faisait un brouillon. Une pièce en route est attendue : un brouillon
    /// rangé sans elle passerait pour complet.
    pub(super) fn park_compose(&mut self) {
        self.signatures_asked.clear();
        let Some(current) = self.compose.take() else {
            return;
        };
        let awaited = self.flight.awaited(current.window) > 0;
        let same = self.is_as_opened(&current) && !self.flight.sends(current.window);
        self.writing.fresh = None;
        if same {
            if awaited {
                self.writing.dropped.insert(current.window);
            }
            return;
        }
        self.writing.left = Some((current.window, current.under));
        if awaited {
            self.writing.waiting.push(current);
        } else {
            self.save_draft(current);
        }
    }

    /// Quitte la rédaction : elle se range, et ce qu'elle couvrait revient.
    pub(super) fn leave_compose(&mut self) {
        self.park_compose();
        if !self.is_reading() {
            self.reader_front = false;
        }
    }

    /// Échap, ou « Retour » : l'éditeur de signature d'abord, il est dessus.
    pub(super) fn step_back(&mut self) {
        if self.editor.is_some() {
            self.writing.back = true;
        } else {
            self.leave_compose();
        }
    }

    /// Un autre message va s'ouvrir : ce qu'on écrivait se range. Rend faux quand une signature à
    /// moitié saisie pose d'abord sa question.
    pub(super) fn makes_room_for(&mut self, id: i64) -> bool {
        if let Some(editor) = &self.editor {
            if editor.saving || editor.unsaved() {
                self.writing.back = !editor.saving;
                self.reader_front = true;
                return false;
            }
            self.editor = None;
        }
        if self.compose.as_ref().is_some_and(|it| it.under != Some(id)) {
            self.park_compose();
        }
        true
    }

    /// La rédaction s'écrit sous le message ouvert.
    pub(super) fn writes_under(&self) -> bool {
        let under = self.compose.as_ref().and_then(|it| it.under);
        self.view == View::Messages && under.is_some() && under == self.selected
    }

    /// La rédaction, ou sa signature, occupe la place du message.
    pub(super) fn covers_the_reader(&self) -> bool {
        self.editor.is_some() || (self.compose.is_some() && !self.writes_under())
    }

    /// La rédaction de ce numéro, où qu'elle en soit : une réponse du service ne va qu'à elle.
    pub(super) fn written_by(&mut self, window: u64) -> Option<&mut Compose> {
        let left = self.writing.waiting.iter_mut();
        let left = left.chain(self.writing.thrown.as_mut());
        crate::drafting::addressed(self.compose.as_mut().into_iter().chain(left), window)
    }

    /// Range ce qui n'attendait plus que ses pièces.
    pub(super) fn save_what_waited(&mut self) {
        let waiting = std::mem::take(&mut self.writing.waiting);
        for it in waiting {
            if self.flight.awaited(it.window) > 0 {
                self.writing.waiting.push(it);
            } else {
                self.save_draft(it);
            }
        }
    }

    /// Une pièce est arrivée, ou n'arrivera pas, pour une rédaction quittée sans rien à garder.
    pub(super) fn was_dropped(&mut self, window: u64) -> bool {
        let dropped = self.writing.dropped.contains(&window);
        if dropped && self.flight.awaited(window) == 0 {
            self.writing.dropped.remove(&window);
        }
        dropped
    }

    /// Un brouillon est rangé. S'il vient d'être quitté, c'est le moment de le dire.
    pub(super) fn draft_stored(&mut self, window: u64, id: Option<i64>) {
        let thrown = self.writing.thrown.as_ref();
        if thrown.is_some_and(|it| it.window == window) {
            // Jeté pendant qu'il se rangeait.
            if let Some(id) = id {
                self.delete_draft(id, false);
            }
            return;
        }
        if let Some(it) = self.written_by(window) {
            // L'identifiant revient dans **son** brouillon : sans lui, l'enregistrement suivant
            // créerait une deuxième ligne. Donné à un autre, il lui ferait écraser celui-ci.
            it.draft = id;
        }
        let left = self.writing.left.take_if(|(it, _)| *it == window);
        // « Annuler l'envoi » ne dure que quelques secondes : cette phrase-ci attendra le départ.
        if let (Some((_, under)), Some(id)) = (left, id)
            && !self.waits_to_say_kept(id, under)
        {
            self.say(Tone::Done, "Brouillon gardé.");
            self.offer = Some(Offer::Draft { id, under });
        }
    }

    /// « Reprendre » : le brouillon revient où il s'écrivait.
    pub(super) fn resume(&mut self, id: i64, under: Option<i64>) {
        self.offer = None;
        self.status = None;
        let Some(draft) = self.drafts.iter().find(|it| it.id == Some(id)).cloned() else {
            self.show_view(View::Drafts);
            return;
        };
        if let Some(message) = under {
            self.view = View::Messages;
            if self.selected != Some(message) {
                self.open_message(message, false);
            }
            self.writing.place = Some((id, message));
        }
        self.worker.ask(Request::Drafts { opening: Some(id) });
        self.reopening = Some(draft);
    }

    /// Ouvre ce brouillon, et range ce qui était en cours d'écriture.
    pub(super) fn replace_compose(&mut self, draft: dto::Draft) {
        let id = draft.id;
        let same = |it: &Compose| id.is_some() && it.draft == id;
        if self.compose.as_ref().is_some_and(same) {
            self.reader_front = true;
            return;
        }
        // Quitté, et sa pièce arrive encore : ce qu'on a ici est plus récent.
        if let Some(at) = self.writing.waiting.iter().position(same) {
            let it = self.writing.waiting.remove(at);
            self.park_compose();
            self.put_on_screen(it);
            return;
        }
        let mut next = self.reopened(draft);
        let place = self.writing.place.take_if(|(it, _)| Some(*it) == id);
        next.under = place.map(|(_, message)| message);
        self.open_compose(next);
    }

    /// « Jeter le brouillon ». Il ne disparaît qu'avec la phrase qui propose de le reprendre.
    fn throw_compose(&mut self) {
        let Some(current) = self.compose.take() else {
            return;
        };
        let empty = self.is_as_opened(&current) || current.is_untouched();
        self.writing.fresh = None;
        if let Some(id) = current.draft {
            self.delete_draft(id, false);
            self.worker.ask(Request::Drafts { opening: None });
        }
        if !self.is_reading() {
            self.reader_front = false;
        }
        if empty && current.draft.is_none() {
            if self.flight.awaited(current.window) > 0 {
                self.writing.dropped.insert(current.window);
            }
            return;
        }
        self.writing.thrown = Some(current);
        self.say(Tone::Done, "Brouillon jeté.");
        self.offer = Some(Offer::Thrown);
    }

    /// « Jeter », dans la liste des brouillons.
    ///
    /// **Rien ne s'efface encore** : le service ne sait pas rendre un brouillon effacé. La demande part
    /// avec la phrase qui propose d'annuler ; fermer l'application avant laisse le brouillon.
    pub(super) fn toss(&mut self, id: i64) {
        let Some(at) = self.drafts.iter().position(|it| it.id == Some(id)) else {
            return;
        };
        let draft = self.drafts.remove(at);
        // Si c'est celui qui est ouvert, la fenêtre perd son identifiant : sa fermeture écrira alors
        // une ligne neuve plutôt que de ressusciter celle qu'on vient de jeter.
        let mut window = None;
        if let Some(it) = self.compose.as_mut().filter(|it| it.draft == Some(id)) {
            it.draft = None;
            window = Some(it.window);
            self.writing.forget_fresh();
        }
        self.say(Tone::Done, "Brouillon jeté.");
        // Le précédent n'a plus de phrase : son tour est passé.
        self.settle_tossed();
        self.writing.tossed = Some((draft, window));
        self.offer = Some(Offer::Tossed);
    }

    /// Efface le brouillon jeté dès que plus rien ne propose de le garder.
    pub(super) fn settle_tossed(&mut self) {
        if self.offer == Some(Offer::Tossed) {
            return;
        }
        if let Some(id) = self.writing.tossed.take().and_then(|(it, _)| it.id) {
            self.delete_draft(id, false);
            self.worker.ask(Request::Drafts { opening: None });
        }
    }

    /// Le service rend encore celui qu'on vient de jeter : la liste ne le montre pas.
    pub(super) fn hide_tossed(&mut self) {
        let tossed = self.writing.tossed.as_ref().and_then(|(it, _)| it.id);
        self.drafts.retain(|it| tossed.is_none() || it.id != tossed);
    }

    /// « Annuler » : il n'était pas effacé, il reprend sa place.
    pub(super) fn keep_tossed(&mut self) {
        self.offer = None;
        self.status = None;
        let Some((draft, window)) = self.writing.tossed.take() else {
            return;
        };
        if let Some(it) = window.and_then(|it| self.written_by(it))
            && it.draft.is_none()
        {
            it.draft = draft.id;
        }
        self.drafts.push(draft);
        self.worker.ask(Request::Drafts { opening: None });
    }

    /// « Annuler » : le brouillon jeté revient, à ranger comme un neuf.
    pub(super) fn take_back(&mut self) {
        self.offer = None;
        self.status = None;
        if let Some(mut back) = self.writing.thrown.take() {
            back.draft = None;
            self.park_compose();
            self.put_on_screen(back);
        }
    }

    /// Demande la signature de ce compte, une seule fois — puis de nouveau à la rédaction suivante,
    /// ou au retour du service, si elle n'a pas pu être lue.
    pub(super) fn know_signature(&mut self, account: i64) {
        if !self.signatures.contains_key(&account) && self.signatures_asked.insert(account) {
            self.worker.ask(Request::Signature { account });
        }
    }

    /// Le sélecteur de fichiers, dans son fil : il attend l'utilisateur, l'interface non.
    fn pick_files(&mut self, ctx: &egui::Context, window: u64) {
        if self.writing.picking.is_some() {
            return;
        }
        let (tell, told) = channel();
        let ctx = ctx.clone();
        let asked = std::thread::Builder::new()
            .name("joindre".to_owned())
            .spawn(move || {
                let _ = tell.send(ask_files());
                ctx.request_repaint();
            });
        match asked {
            Ok(_) => self.writing.picking = Some((window, told)),
            Err(error) => self.say(Tone::Failed, format!("Aucun fichier choisi — {error}")),
        }
    }

    /// Ce que le sélecteur a rendu, pour la rédaction qui l'a ouvert et pour aucune autre.
    pub(super) fn take_picked(&mut self) {
        let Some((window, told)) = &self.writing.picking else {
            return;
        };
        let (window, files) = match told.try_recv() {
            Ok(files) => (*window, files),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => (*window, Vec::new()),
        };
        self.writing.picking = None;
        if !files.is_empty() {
            self.join(window, files);
        }
    }

    /// Joint ces fichiers à cette rédaction.
    fn join(&mut self, window: u64, files: Vec<std::path::PathBuf>) {
        if self.compose.as_ref().is_none_or(|it| it.window != window) {
            self.say(
                Tone::Attention,
                "Ce message n'est plus ouvert : les fichiers choisis n'y sont pas joints.",
            );
            return;
        }
        if self.flight.sends(window) {
            // Le service a déjà pris le message : la pièce disparaîtrait avec sa fenêtre.
            self.say(
                Tone::Attention,
                "Ce message est en train de partir : les fichiers n'y sont pas joints.",
            );
            return;
        }
        for file in files {
            match Utf8PathBuf::from_path_buf(file) {
                Ok(path) => {
                    // Le rangement lit et compresse le fichier : l'interface ne l'attend pas, et
                    // la pièce apparaît à la réponse.
                    self.flight.attach(window);
                    self.worker.ask(Request::Attach { path, window });
                }
                Err(file) => {
                    if let Some(it) = self.written_by(window) {
                        it.missing
                            .push(format!("{} : nom illisible", file.display()));
                    }
                }
            }
        }
    }

    /// Les touches de la liste d'adresses, prises avant le champ, qui garderait les flèches : ↓ et ↑
    /// choisissent, Entrée écrit l'adresse, Échap ferme la liste. Rend le champ qu'Entrée a rempli.
    fn choose_address(
        &mut self,
        ui: &mut egui::Ui,
        window: u64,
        pending: &mut Pending,
    ) -> Option<egui::Id> {
        let field = self.suggesting?;
        if self.suggestions.is_empty() || self.is_covered() {
            return None;
        }
        let id = address_id(compose_id(window), field);
        let pressed = |key| ui.input_mut(|it| it.consume_key(egui::Modifiers::NONE, key));
        if pressed(egui::Key::Escape) {
            self.suggestions.clear();
            // egui retire le curseur sur Échap, avant qu'on ait la main.
            ui.memory_mut(|it| it.request_focus(id));
            return None;
        }
        if !ui.memory(|it| it.has_focus(id)) {
            return None;
        }
        let token = self.suggest_token;
        let now = self.writing.proposed.filter(|it| it.0 == token);
        let mut at = now.map(|it| it.1);
        let last = self.suggestions.len() - 1;
        if pressed(egui::Key::ArrowDown) {
            at = Some(at.map_or(0, |it| (it + 1).min(last)));
        }
        if pressed(egui::Key::ArrowUp) {
            at = at.and_then(|it| it.checked_sub(1));
        }
        self.writing.proposed = at.map(|it| (token, it));
        let chosen = self.suggestions.get(at?)?;
        if !pressed(egui::Key::Enter) {
            return None;
        }
        pending.insert = Some((field, insertable(chosen)));
        self.writing.proposed = None;
        Some(id)
    }

    /// La rédaction, dans la place qu'on lui donne.
    pub(super) fn compose_zone(&mut self, ui: &mut egui::Ui) {
        let Some(mut draft) = self.compose.clone() else {
            return;
        };
        self.know_signature(draft.account);
        let mut pending = Pending::default();
        let inserted = self.choose_address(ui, draft.window, &mut pending);
        let (dropped, hovering) = ui.input(|it| {
            let files = it.raw.dropped_files.iter();
            let files: Vec<_> = files.map(|it| it.path().to_path_buf()).collect();
            (files, !it.raw.hovered_files.is_empty())
        });
        let edge = if hovering {
            theme::accent(ui.ctx())
        } else {
            theme::border(ui.ctx())
        };
        egui::Frame::NONE
            .fill(ui.visuals().extreme_bg_color)
            .stroke(egui::Stroke::new(1.0, edge))
            .inner_margin(egui::Margin {
                left: 14,
                right: 14,
                top: 7,
                bottom: 14,
            })
            .show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.compose_form(ui, &mut draft, &mut pending);
            });

        if let Some(index) = pending.detach
            && index < draft.attachments.len()
        {
            // Retirée du brouillon seulement : son blob reste dans le magasin et devient orphelin,
            // ce que `mail doctor` compte.
            draft.attachments.remove(index);
        }
        if pending.edit_signature && self.editor.is_none() {
            self.editor = Some(crate::signature::Editor::new(
                draft.account,
                self.signatures.get(&draft.account).cloned().flatten(),
            ));
        }
        // Un fichier déposé dans l'image même du clic : le bouton ne le savait pas encore en route.
        if pending.send && dropped.is_empty() {
            self.flight.send(draft.window, draft.draft);
            self.sending = Some(draft.clone());
            // **La coquille demande la signature, elle ne la compose pas.** Le brouillon porte
            // `sign`, et c'est le démon qui l'ajoute par `Draft::sign_with`.
            self.worker.ask(Request::Send(Box::new(draft.clone())));
        }
        self.settle_completion(&mut draft, &pending);
        if let (Some(id), Some((field, _))) = (inserted, &pending.insert) {
            // Le curseur était dans le fragment remplacé : l'adresse suivante se tape à la fin.
            let text = match field {
                Field::To => &draft.to,
                Field::Cc => &draft.cc,
                Field::Bcc => &draft.bcc,
            };
            put_cursor(ui, id, text.chars().count());
        }
        // Toujours réécrit : une frappe n'est pas perdue à l'image suivante.
        let window = draft.window;
        self.compose = Some(draft);
        if !dropped.is_empty() {
            self.join(window, dropped);
        }
        if pending.pick {
            self.pick_files(ui.ctx(), window);
        }
        if pending.throw {
            self.throw_compose();
        }
    }

    /// La hauteur de la réponse, sous son message. Toute la place, quand il n'y en a pas pour deux.
    pub(super) fn answer_height(room: f32) -> f32 {
        if room < SHARED {
            room
        } else {
            (room * 0.47).clamp(300.0, 460.0)
        }
    }

    /// La marge autour du cadre.
    pub(super) fn writing_frame() -> egui::Frame {
        egui::Frame::NONE.inner_margin(egui::Margin {
            left: EDGE as i8,
            right: EDGE as i8,
            top: 12,
            bottom: 12,
        })
    }

    /// L'éditeur de signature, à la place de la rédaction qui l'a ouvert. Elle attend dessous.
    ///
    /// Enregistrer écrit une ligne dans le store ; l'éditeur se ferme à la réponse.
    pub(super) fn signature_zone(&mut self, ui: &mut egui::Ui) {
        // Sorti de l'état pendant le dessin : le layouter emprunte le document.
        let Some(mut editor) = self.editor.take() else {
            return;
        };
        let closing = std::mem::take(&mut self.writing.back);
        // Pendant l'enregistrement, on reste : l'envoi a son propre fil, et un « Envoyer » cliqué dessous
        // le doublait. Le message partait avec la signature d'avant.
        let closed = !editor.saving && {
            let unsaved = editor.unsaved();
            editor.leaving.settle(ui, closing, unsaved)
        };
        let name = self
            .accounts
            .iter()
            .find(|it| it.id == editor.account)
            .map_or("—", |it| it.address.as_deref().unwrap_or(&it.name));
        ui.horizontal(|ui| {
            ui.weak("Signature de");
            ui.label(name);
        });
        ui.separator();
        let mut outcome = crate::signature::Outcome::Idle;
        egui::ScrollArea::vertical()
            .id_salt("signature")
            .auto_shrink([false, false])
            .show(ui, |ui| outcome = editor.show(ui));
        match outcome {
            crate::signature::Outcome::Save => {
                editor.saving = true;
                self.worker.ask(Request::SetSignature {
                    account: editor.account,
                    signature: Some(editor.document().clone()),
                });
                self.editor = Some(editor);
            }
            crate::signature::Outcome::Cancel if editor.saving => self.editor = Some(editor),
            crate::signature::Outcome::Cancel => {}
            crate::signature::Outcome::Idle => self.editor = (!closed).then_some(editor),
        }
        if self.editor.is_none() && self.compose.is_none() && !self.is_reading() {
            self.reader_front = false;
        }
    }

    /// Ceux qu'une réponse à l'expéditeur seul laisserait de côté.
    pub(super) fn everyone_else(
        &self,
        message: &dto::Message,
        to: &[String],
    ) -> Vec<(Option<String>, String)> {
        // On compare des **adresses entières** : `anne@x.fr` n'est pas `marianne@x.fr`. Et chaque
        // ligne de `to` est une boîte, quoi que dise le nom que l'expéditeur y a mis.
        let known: Vec<String> = to
            .iter()
            .map(|it| addresses::one(it).1.to_lowercase())
            .chain(self.accounts.iter().filter_map(own_address))
            .chain([message.row.from.to_lowercase()])
            .collect();
        message
            .to
            .iter()
            .map(|it| addresses::one(it))
            .filter(|(_, address)| !known.contains(&address.to_lowercase()))
            .collect()
    }

    /// « Ajouter Marc Olivier », sous un message qui avait d'autres destinataires.
    fn add_the_others(&self, ui: &mut egui::Ui, draft: &mut Compose) {
        let message = self.message.as_ref();
        let Some(message) = message.filter(|it| draft.under == Some(it.row.id)) else {
            return;
        };
        // Une foule ne s'ajoute pas d'un clic : voir `start_reply`.
        if !draft.cc.is_empty() || is_a_crowd(message) {
            return;
        }
        let others = self.everyone_else(message, &Compose::recipients(&draft.to));
        let label = match &others[..] {
            [] => return,
            [(name, address)] => {
                let name = mailapi::sender::shown(name.as_deref(), address);
                format!("Ajouter {}", elide(name, 24))
            }
            many => format!("Ajouter les {} autres", many.len()),
        };
        let everyone: Vec<String> = others
            .iter()
            .map(|(name, address)| addresses::write(name.as_deref(), address))
            .collect();
        let everyone = everyone.join(", ");
        let button = ui.add(bare(ui, &label)).on_hover_text(&everyone);
        if button.clicked() {
            draft.cc = everyone;
        }
    }

    /// « De » : le compte qui envoie, et les autres au clic.
    ///
    /// **Tous les comptes s'y montrent, pas seulement ceux qui peuvent envoyer** : les autres sont
    /// grisés, avec le geste qui les rend utilisables.
    fn sender_line(&self, ui: &mut egui::Ui, draft: &mut Compose) {
        let named = |it: &dto::Account| {
            let address = it.address.clone().unwrap_or_default();
            (self.names.short(Some(it.id), &it.name).to_owned(), address)
        };
        let job = |ui: &egui::Ui, (name, address): &(String, String)| {
            let mut job = egui::text::LayoutJob::default();
            let font = theme::strong_font(ui.ctx(), theme::BODY_SIZE);
            let strong = ui.visuals().strong_text_color();
            job.append(name, 0.0, egui::TextFormat::simple(font, strong));
            if address != name && !address.is_empty() {
                let font = egui::FontId::proportional(theme::BODY_SIZE);
                let weak = ui.visuals().weak_text_color();
                job.append(
                    &format!(" {address}"),
                    4.0,
                    egui::TextFormat::simple(font, weak),
                );
            }
            job
        };
        let current = self.accounts.iter().find(|it| it.id == draft.account);
        let current = current.map_or_else(|| ("—".to_owned(), String::new()), named);
        // Une longue adresse se coupe : entière, elle élargirait le volet et tout ce qui suit.
        if self.accounts.len() <= 1 {
            ui.add(egui::Label::new(job(ui, &current)).truncate());
            return;
        }
        let button = ui
            .scope(|ui| {
                ui.visuals_mut().widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
                ui.spacing_mut().button_padding.x = 0.0;
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let said = format!("Compte qui envoie : {} {}", current.0, current.1);
                drop_button(ui, job(ui, &current), &said)
            })
            .inner;
        theme::menu(&button).show(|ui| {
            ui.set_min_width(230.0);
            for account in &self.accounts {
                let label = job(ui, &named(account));
                if account.can_send && account.enabled {
                    let chosen = account.id == draft.account;
                    if theme::entry(ui, chosen, label).clicked() {
                        draft.account = account.id;
                        ui.close();
                    }
                    continue;
                }
                let why = if account.enabled {
                    let where_to = self.where_to_set("Serveur d'envoi…");
                    format!("Pas de serveur d'envoi. {where_to}")
                } else if self.worker.is_remote() {
                    format!("Compte en pause. {}", self.where_to_set(""))
                } else {
                    "Compte en pause : reconnectez-le dans Paramètres pour envoyer avec lui."
                        .to_owned()
                };
                ui.add_enabled(false, egui::Button::selectable(false, label))
                    .on_disabled_hover_text(why);
            }
        });
    }

    /// Le formulaire de rédaction, dans le `Ui` qu'on lui donne. Il dessine et relève ;
    /// [`Self::compose_zone`] décide.
    pub(super) fn compose_form(
        &self,
        ui: &mut egui::Ui,
        draft: &mut Compose,
        pending: &mut Pending,
    ) {
        // Une rédaction n'hérite ni du curseur ni de l'historique de la précédente : Ctrl+Z y
        // ramènerait le texte d'un autre message. Et l'identifiant ne dépend pas du panneau : quand
        // le message auquel on répond quitte la liste, le curseur reste où il était.
        let builder = egui::UiBuilder::new()
            .id(compose_id(draft.window))
            .max_rect(ui.available_rect_before_wrap());
        ui.scope_builder(builder, |ui| {
            self.compose_fields(ui, draft, pending);
        });
    }

    fn compose_fields(&self, ui: &mut egui::Ui, draft: &mut Compose, pending: &mut Pending) {
        // Il part tel qu'il est : ce qu'on y ajouterait maintenant serait jeté avec lui.
        if self.flight.sends(draft.window) {
            ui.disable();
        }
        ui.spacing_mut().item_spacing.y = 0.0;
        let ink = ui.visuals().strong_text_color();
        // Ctrl+Entrée envoie. **Consommé avant le corps** : il y verrait sinon une Entrée. Sous une
        // question ou un menu, qui ne retiennent que les clics, il n'envoie rien.
        let shortcut = ui
            .input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter))
            && !self.is_covered();

        // Ce qui ne se montre qu'au clic, et reste ensuite : vider un champ ne doit pas le retirer
        // sous le curseur. Dans la mémoire d'egui, pas dans le brouillon.
        let (copies_id, subject_id) = (ui.id().with("copies"), ui.id().with("objet"));
        let kept = |ui: &egui::Ui, id| ui.data(|it| it.get_temp(id)).unwrap_or(false);
        let mut copies = !draft.cc.is_empty() || !draft.bcc.is_empty() || kept(ui, copies_id);
        // L'objet d'une réponse est celui du message, juste au-dessus.
        let mut subject = !self.writes_under() || kept(ui, subject_id);
        let label = if copies { LABEL_WIDE } else { LABEL };

        // Le curseur attend où l'on écrira : le destinataire s'il manque, le corps sinon — au
        // début, une citation étant dessous.
        let body_id = ui.id().with("corps");
        let placed = ui.id().with("curseur");
        let place = !kept(ui, placed);
        if place {
            ui.data_mut(|it| it.insert_temp(placed, true));
            if draft.is_sendable() {
                put_cursor(ui, body_id, 0);
                ui.memory_mut(|it| it.request_focus(body_id));
            }
        }

        // **Le bas d'abord** : la signature, les pièces et les boutons gardent leur place, et ce qui
        // est au-dessus défile quand la fenêtre est trop petite pour tout.
        let known = self.signatures.get(&draft.account);
        let signature = known.and_then(Option::as_ref);
        let signs = match known {
            Some(None) => None,
            Some(Some(_)) => Some("Signature"),
            None => Some("Signature pas encore lue"),
        };
        let foreseen = self.said_below(draft);
        let below = Below::of(ui, signs, foreseen.as_ref(), ui.available_width());
        let pieces = draft.attachments.len().min(PIECES) as f32 * LINE;
        let own = ui.id();
        let above = (ui.available_height() - below.height() - pieces).max(0.0);
        let scroll = egui::ScrollArea::vertical()
            .id_salt("haut")
            .max_height(above)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false]);
        scroll.show(ui, |ui| {
            // Ce qu'il reste au-dessus du bas. Compté depuis le début : un volet qui défile est sans fin.
            let start = ui.cursor().top();
            let left = |ui: &egui::Ui| above - (ui.cursor().top() - start) - 0.5;

            // Le champ d'adresses qui a le focus, pour y ancrer la liste des propositions.
            let mut focused: Option<egui::Response> = None;
            let mut watch = |field: Field, text: &str, it: egui::Response| {
                pending.clicked |= it.clicked();
                if it.has_focus() {
                    pending.active = Some((field, text.to_owned()));
                    focused = Some(it);
                }
            };

            // Un seul compte, et c'est lui : rien à choisir, donc rien à montrer.
            let alone = matches!(&self.accounts[..], [it] if it.id == draft.account);
            if !alone {
                line(ui, label, "De", |ui| self.sender_line(ui, draft));
            }
            let [to_id, cc_id, bcc_id] =
                [Field::To, Field::Cc, Field::Bcc].map(|it| address_id(own, it));
            let to = line(ui, label, "À", |ui| {
                // Les liens au bout de la ligne, et le champ dans la place qui reste.
                let layout = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(ui.available_size(), layout, |ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    let hint = "Mettre quelqu'un en copie, visible ou cachée";
                    if !copies && ui.add(bare(ui, "Copie")).on_hover_text(hint).clicked() {
                        copies = true;
                    }
                    let hint = draft.subject.as_str();
                    if !subject && ui.add(bare(ui, "Objet")).on_hover_text(hint).clicked() {
                        subject = true;
                    }
                    self.add_the_others(ui, draft);
                    copies |= !draft.cc.is_empty();
                    people(
                        ui,
                        to_id,
                        &mut draft.to,
                        ink,
                        ("À", "adresse, ou un nom du carnet"),
                    )
                })
                .inner
            });
            if place && !draft.is_sendable() {
                to.request_focus();
            }
            watch(Field::To, &draft.to, to);
            if copies {
                let cc = line(ui, label, "Copie", |ui| {
                    people(ui, cc_id, &mut draft.cc, ink, ("Copie", ""))
                });
                watch(Field::Cc, &draft.cc, cc);
                let bcc = line(ui, label, "Copie cachée", |ui| {
                    let hint = "invisible pour les autres destinataires";
                    people(ui, bcc_id, &mut draft.bcc, ink, ("Copie cachée", hint))
                });
                watch(Field::Bcc, &draft.bcc, bcc);
            }
            if subject {
                line(ui, label, "Objet", |ui| {
                    ui.add(plain(&mut draft.subject, ink)).named("Objet")
                });
            }
            ui.data_mut(|it| {
                it.insert_temp(copies_id, copies);
                it.insert_temp(subject_id, subject);
            });
            if let Some(notice) = &draft.notice {
                let text = egui::RichText::new(notice).color(theme::warn(ui.ctx()));
                ui.add(egui::Label::new(text).wrap());
            }
            self.propose(ui, focused.as_ref(), pending);
            if !draft.missing.is_empty() {
                let most = (left(ui) - UNDER_MISSING).max(LINE);
                missing_list(ui, &draft.missing, most);
                if ui.button(checked(&draft.missing)).clicked() {
                    draft.missing.clear();
                }
            }
            ui.add_space(4.0);
            ui.add(egui::Separator::default().spacing(1.0));

            let height = left(ui).max(LEAST_BODY);
            // **La signature est montrée, pas seulement ajoutée** : sous le texte, là où elle partira,
            // avec ses puces et ses liens. Le texte lui laisse sa place.
            let shown = signature.filter(|_| draft.sign);
            // Sa hauteur est celle de l'image d'avant : elle dépend de la police et des lignes coupées.
            let preview_id = own.with("aperçu");
            let measured: Option<f32> = ui.data(|it| it.get_temp(preview_id));
            let under = shown.map_or(0.0, |it| {
                let row = ui.text_style_height(&egui::TextStyle::Body);
                measured.unwrap_or(it.text.split('\n').count() as f32 * row)
            });
            let most = SIGNATURE_PREVIEW.max(height / 2.0);
            let rest = height - ABOVE_TEXT - under.min(most) - 0.5;
            let (rows, blank) = filling(ui, rest);
            egui::ScrollArea::vertical()
                .id_salt("corps")
                .max_height(height)
                .min_scrolled_height(LEAST_BODY)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(ABOVE_TEXT);
                    ui.add(
                        egui::TextEdit::multiline(&mut draft.text)
                            .text_color(ink)
                            .id(body_id)
                            .frame(egui::Frame::NONE.inner_margin(egui::Margin {
                                bottom: blank,
                                ..egui::Margin::ZERO
                            }))
                            .margin(egui::Margin::ZERO)
                            .font(egui::FontId::proportional(BODY_TEXT))
                            .desired_width(f32::INFINITY)
                            .desired_rows(rows)
                            .hint_text("Votre message"),
                    )
                    .named("Message");
                    if let Some(signature) = shown {
                        let drawn = ui.scope(|ui| signature_preview(ui, signature)).response;
                        let drawn = drawn.rect.height();
                        if (drawn - under).abs() > 0.1 {
                            ui.ctx().request_repaint();
                        }
                        ui.data_mut(|it| it.insert_temp(preview_id, drawn));
                    }
                });
        });

        let said = self.said_below(draft);
        if said != foreseen {
            // Tranché ou tapé à l'instant : la hauteur du bas suit à l'image d'après.
            ui.ctx().request_repaint();
        }
        let ready = said.is_none();
        egui::ScrollArea::vertical()
            .id_salt("pièces")
            .max_height(pieces)
            .show(ui, |ui| {
                for (index, it) in draft.attachments.iter().enumerate() {
                    let left = egui::Layout::left_to_right(egui::Align::Center);
                    let size = egui::vec2(ui.available_width(), LINE);
                    ui.allocate_ui_with_layout(size, left, |ui| {
                        // Le tiers de plus que fait le base64 décide si un message passe la limite
                        // du serveur.
                        let sent = it.size.saturating_mul(4).div_ceil(3);
                        let name = elide(&it.filename, 60);
                        let said = format!("{name}, {}", human::bytes(it.size));
                        ui.scope(|ui| {
                            ui.set_max_width(ui.available_width() - REMOVE);
                            let shown = egui::RichText::new(said).small();
                            ui.add(egui::Label::new(shown).truncate())
                        })
                        .inner
                        .on_hover_text(format!("{} dans le message envoyé", human::bytes(sent)));
                        ui.add_space(6.0);
                        let remove = ui.add(bare(ui, "Retirer"));
                        if remove.named(&format!("Retirer {name}")).clicked() {
                            pending.detach = Some(index);
                        }
                    });
                }
            });

        // Côte à côte si elles tiennent ; l'une sous l'autre sinon. **Rien ne dépasse** : une ligne
        // trop longue élargirait le volet, et le bout de la suivante en sortirait.
        let row = |ui: &mut egui::Ui, height: f32, add: &mut dyn FnMut(&mut egui::Ui)| {
            let size = egui::vec2(ui.available_width(), height);
            let left = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(size, left, |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                add(ui);
            });
        };
        let mut sign = |ui: &mut egui::Ui| {
            if let Some(label) = signs {
                ui.checkbox(&mut draft.sign, label)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(if known.is_some() {
                        "Ajoutée à la fin du message"
                    } else {
                        "Elle sera jointe si ce compte en a une."
                    });
            }
        };
        let say = |ui: &mut egui::Ui| {
            if let Some((turning, text)) = &said {
                if *turning {
                    ui.spinner();
                }
                let shown = egui::Label::new(egui::RichText::new(text).weak()).wrap();
                let _ = ui.add(shown).announced(text, false);
            }
        };
        if below.together {
            row(ui, LINE, &mut |ui| {
                sign(ui);
                say(ui);
            });
        } else {
            if signs.is_some() {
                row(ui, LINE, &mut sign);
            }
            row(ui, below.said, &mut |ui| say(ui));
        }
        ui.add_space(8.0);
        let left = egui::Layout::left_to_right(egui::Align::Center);
        let size = egui::vec2(ui.available_width(), CONTROL);
        ui.allocate_ui_with_layout(size, left, |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.spacing_mut().button_padding.x = 14.0;
            ui.spacing_mut().interact_size.y = CONTROL;
            let send = ui
                .add_enabled(ready, theme::primary("Envoyer"))
                .on_hover_text(format!(
                    "Le message part quelques secondes après, {} — {SEND_KEY}",
                    self.sent_while().clause()
                ));
            pending.send |= send.clicked() || (ready && shortcut);
            let join = ui
                .add_enabled(
                    CAN_PICK && !self.asks_files(draft.window),
                    egui::Button::new("Joindre un fichier"),
                )
                .on_hover_text("Ou déposez-le dans la fenêtre")
                .on_disabled_hover_text(if CAN_PICK {
                    "Le choix est déjà ouvert."
                } else {
                    "Déposez le fichier dans la fenêtre pour le joindre."
                });
            pending.pick |= join.clicked();
            let more = ui.button("Plus");
            theme::menu(&more).show(|ui| {
                ui.set_min_width(180.0);
                let label = match known {
                    Some(None) => "Ajouter une signature…",
                    Some(Some(_)) => "Modifier la signature…",
                    None => "Signature…",
                };
                let edit = ui
                    .add_enabled(known.is_some(), egui::Button::new(label))
                    .on_disabled_hover_text(
                        "La signature de ce compte n'a pas encore pu être lue : en écrire une \
                         remplacerait la vraie.",
                    );
                if edit.clicked() {
                    pending.edit_signature = true;
                    ui.close();
                }
            });
            if below.beside {
                let right = egui::Layout::right_to_left(egui::Align::Center);
                ui.with_layout(right, |ui| {
                    pending.throw |= ui.add(bare(ui, THROW)).clicked();
                });
            }
        });
        if !below.beside {
            let size = egui::vec2(ui.available_width(), LINE);
            ui.allocate_ui_with_layout(size, left, |ui| {
                pending.throw |= ui.add(bare(ui, THROW)).clicked();
            });
        }
    }

    fn asks_files(&self, window: u64) -> bool {
        let picking = self.writing.picking.as_ref();
        picking.is_some_and(|(asked, _)| *asked == window)
    }

    /// Ce qui retient l'envoi, et vrai si c'est une attente ; `None` : rien ne le retient.
    ///
    /// **Rien ne part tant qu'une pièce voyage** : le message arriverait sans elle, et personne ne le
    /// verrait avant le destinataire.
    fn said_below(&self, draft: &Compose) -> Option<(bool, String)> {
        let awaited = self.flight.awaited(draft.window);
        if self.flight.is_sending() {
            Some((true, "Préparation de l'envoi…".to_owned()))
        } else if awaited > 0 {
            let text = match awaited {
                1 => "La pièce jointe arrive : l'envoi l'attend.".to_owned(),
                many => format!("{many} pièces jointes arrivent : l'envoi les attend."),
            };
            Some((true, text))
        } else if self.asks_files(draft.window) {
            Some((false, "Choix d'un fichier…".to_owned()))
        } else if !draft.missing.is_empty() {
            let text = if checked(&draft.missing) == CHECKED {
                "Message relu en partie : vérifiez-le, puis cliquez « J'ai vérifié »."
            } else {
                "Une pièce manque : joignez-la de nouveau, ou cliquez « Continuer sans »."
            };
            Some((false, text.to_owned()))
        } else if !draft.is_sendable() {
            Some((false, "Il manque un destinataire.".to_owned()))
        } else {
            None
        }
    }

    /// Les adresses du carnet, sous le champ qui a le focus. Elles flottent : rien ne bouge.
    fn propose(&self, ui: &egui::Ui, focused: Option<&egui::Response>, pending: &mut Pending) {
        let (Some((field, _)), Some(anchor)) = (pending.active.as_ref(), focused) else {
            return;
        };
        let field = *field;
        if self.suggesting != Some(field) || self.suggestions.is_empty() || !ui.is_enabled() {
            return;
        }
        egui::Popup::from_response(anchor)
            .open(true)
            .width(anchor.rect.width())
            .gap(2.0)
            .layout(egui::Layout::top_down_justified(egui::Align::Min))
            // Les propositions s'en vont d'elles-mêmes, avec le focus ou la frappe : un clic
            // dehors ne doit pas les fermer « pour de bon ».
            .close_behavior(egui::PopupCloseBehavior::IgnoreClicks)
            .show(|ui| {
                let at = self.writing.proposed;
                for (rank, suggestion) in self.suggestions.iter().enumerate() {
                    let chosen = at == Some((self.suggest_token, rank));
                    // Le nom **et** l'adresse : une liste de noms ne sépare pas deux homonymes.
                    let mut button = theme::entry(ui, chosen, &suggestion.label);
                    if chosen {
                        // Le curseur reste dans le champ : le choix se dit.
                        button = button.announced(&suggestion.label, false);
                    }
                    let button = button.on_hover_text(format!(
                        "Envoyés : {}, reçus : {}",
                        suggestion.seen_to, suggestion.seen_from
                    ));
                    if button.clicked() {
                        pending.insert = Some((field, insertable(suggestion)));
                    }
                }
            });
    }

    /// Consomme ce que le formulaire a relevé : une proposition cliquée, ou un champ actif.
    fn settle_completion(&mut self, draft: &mut Compose, pending: &Pending) {
        if let Some((field, text)) = &pending.insert {
            // **Remplacer le dernier fragment, pas tout le champ** : il y a peut-être déjà trois
            // destinataires.
            let target = match field {
                Field::To => &mut draft.to,
                Field::Cc => &mut draft.cc,
                Field::Bcc => &mut draft.bcc,
            };
            *target = replace_last(target, text);
            self.suggestions.clear();
            self.suggesting = None;
            self.suggest_for.clear();
        } else if let Some((field, text)) = &pending.active {
            let fragment = last_fragment(text);
            // Un champ vide ne propose les mieux classés qu'au clic : le curseur posé d'office à
            // l'ouverture couvrirait le formulaire d'une liste que personne n'a demandée.
            if fragment.is_empty() && !pending.clicked && self.suggesting != Some(*field) {
                self.suggestions.clear();
                return;
            }
            // **Ne redemander que si le fragment a changé** : egui redessine soixante fois par
            // seconde, et le fil du service est sériel.
            if self.suggesting != Some(*field) || self.suggest_for != fragment {
                self.suggesting = Some(*field);
                self.suggest_for = fragment.clone();
                self.suggest_token = self.suggest_token.wrapping_add(1);
                self.worker.ask(Request::Complete {
                    prefix: fragment,
                    token: self.suggest_token,
                });
            }
        } else {
            self.suggestions.clear();
            self.suggesting = None;
        }
    }
}

#[cfg(test)]
#[path = "writing_tests.rs"]
pub(super) mod tests;
