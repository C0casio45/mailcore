//! Les pièces jointes du message ouvert : le panneau, les vignettes, l'aperçu, l'enregistrement.
//!
//! ## Rien n'est fait ici, tout est demandé
//!
//! Le panneau dessine un état et range ce qu'il veut dans [`Parts::take_asks`] : lire une pièce,
//! décoder une image, dire une phrase. Un panneau que personne ne touche ne demande que des
//! vignettes, et celles-là sont bornées en taille, en nombre, et lues une à la fois.
//!
//! ## Une pièce n'est jugée que sur ses octets
//!
//! Le nom suffit pour se méfier, jamais pour rassurer. « Enregistrer » lit donc d'abord la pièce ;
//! un programme déguisé en photo s'arrête à la confirmation comme les autres.
//!
//! ## Une lecture, trois raisons
//!
//! `crate::fetching` ignore une demande identique à une demande en cours : la vignette, l'aperçu et
//! l'enregistrement d'une même pièce partagent **une** réponse. Chaque pièce retient donc ce
//! qu'on attend d'elle, et [`Parts::arrived`] sert tout le monde.

use std::time::{Duration, Instant};

use mailapi::{dto, human};
use mailhtml::blocks::Block;
use mailview::Link;

use crate::fetching::{Order, Outcome, PartBytes, Piece, Reason};
use crate::page::{Mode, Page};
use crate::pieces::{self, Class, Danger, Kind, TextPreview, WebPage};
use crate::spoken::Spoken as _;
use crate::studio::{Decoded, Laid, PageJob, Sheet};
use crate::theme::{self, Tone};

/// La vignette, en points.
const THUMB: egui::Vec2 = egui::vec2(150.0, 95.0);
/// Le côté décodé d'une vignette : le double, pour un écran dense.
const THUMB_PIXELS: u32 = 300;
/// Au-delà, une image n'est pas lue sans qu'on la demande.
const THUMB_BYTES: u64 = 8 * 1024 * 1024;
/// Combien de vignettes par message.
const THUMBS: usize = 12;
/// Ce qu'on attend avant de lire des vignettes : parcourir la liste ne télécharge rien.
const THUMB_DELAY: Duration = Duration::from_millis(250);
/// Une ligne de pièce : la hauteur d'un bouton.
const ROW: f32 = 30.0;
/// Une pièce dans son cadre, et le blanc d'après.
const BOX: f32 = 50.0;
/// Au-delà de ce nombre, la liste défile sur elle-même.
const ROWS_SHOWN: usize = 5;

pub const PREVIEW_KEY: egui::Key = egui::Key::V;
pub const SAVE_KEY: egui::Key = egui::Key::S;
/// Bascule entre la mise en page et le texte, ici et dans le lecteur.
pub const LAYOUT_KEY: egui::Key = egui::Key::M;

/// Où va une image décodée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Thumb,
    /// L'aperçu, à la taille du volet.
    Fit,
    /// L'aperçu à 100 %.
    Full,
}

/// L'image d'une pièce, et pourquoi on l'a demandée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picture {
    pub id: i64,
    pub part: usize,
    pub usage: Use,
}

/// Ce que le panneau demande.
pub enum Ask {
    Fetch(Order),
    Cancel {
        id: i64,
        part: usize,
    },
    Decode {
        key: Picture,
        bytes: PartBytes,
        max_side: u32,
    },
    /// Mettre en page la pièce en aperçu.
    LayOut(PageJob),
    /// Elle n'est plus en aperçu.
    ForgetPage,
    Say(Tone, String),
}

/// Ce que le nom et le type déclaré laissent croire. Sert à ranger les boutons, jamais à décider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Guess {
    Image,
    Text,
    Pdf,
    /// Un format connu, sans aperçu.
    Closed,
    Unknown,
}

fn guess(name: &str, mime: &str) -> Guess {
    let extension = name
        .rsplit_once('.')
        .map(|(_, it)| it.to_lowercase())
        .unwrap_or_default();
    let mime = mime.to_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "jfif" | "gif" | "webp" | "bmp" => return Guess::Image,
        "txt" | "csv" | "tsv" | "md" | "log" | "json" | "xml" | "ics" | "vcf" | "eml" | "yml"
        | "yaml" | "ini" | "html" | "htm" | "svg" => return Guess::Text,
        "pdf" => return Guess::Pdf,
        "zip" | "7z" | "rar" | "gz" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt"
        | "ods" | "odp" | "rtf" | "mp3" | "mp4" | "mov" | "avi" | "wav" | "heic" | "tif"
        | "tiff" | "p7s" | "p7m" => return Guess::Closed,
        _ => {}
    }
    match mime.as_str() {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp" => Guess::Image,
        "application/json" | "application/xml" | "message/rfc822" => Guess::Text,
        "application/pdf" => Guess::Pdf,
        it if it.starts_with("text/") => Guess::Text,
        it if it.starts_with("audio/") || it.starts_with("video/") => Guess::Closed,
        _ => Guess::Unknown,
    }
}

/// Ce qu'est un fichier sans aperçu, d'après son nom : celui des octets, un paquet ZIP, n'aide pas.
fn family(name: &str, mime: &str) -> &'static str {
    let extension = name.rsplit_once('.').map(|it| it.1.to_lowercase());
    let mime = mime.to_lowercase();
    let office = |kind: &str| mime.contains("officedocument") && mime.contains(kind);
    match extension.as_deref().unwrap_or_default() {
        "xls" | "xlsx" | "ods" => "Tableur",
        "doc" | "docx" | "odt" | "rtf" => "Document",
        "ppt" | "pptx" | "odp" => "Présentation",
        "zip" | "7z" | "rar" | "gz" => "Archive",
        "" if office("spreadsheet") || mime == "application/vnd.ms-excel" => "Tableur",
        "" if office("wordprocessing") || mime == "application/msword" => "Document",
        "" if office("presentation") => "Présentation",
        _ => "Fichier",
    }
}

/// Une vignette.
enum Thumb {
    /// Pas une image, ou trop lourde pour être lue d'office.
    None,
    Queued,
    Reading,
    Decoding,
    Ready(egui::TextureHandle),
    Broken,
}

/// Une pièce.
struct Item {
    /// Le nom reçu. **Jamais affiché** : voir [`pieces::safe_file_name`].
    raw: Option<String>,
    name: String,
    /// Le nom reçu portait des caractères invisibles.
    disguised: bool,
    size: u64,
    guess: Guess,
    /// Ce que son nom en dit, quand elle n'a pas d'aperçu.
    family: &'static str,
    /// Le danger que le nom seul annonce.
    feared: Option<Danger>,
    /// Le verdict sur les octets, une fois lus.
    class: Option<Class>,
    /// Une page web qui se met en page, une fois lue.
    web: bool,
    /// Un dessin SVG, une fois lu.
    drawing: bool,
    /// Montrée dans le corps du message.
    embedded: bool,
    thumb: Thumb,
    /// Une lecture est en route.
    reading: bool,
    /// À enregistrer dès qu'elle est lue.
    to_save: bool,
    /// La confirmation est à l'écran.
    asking: bool,
    /// Les octets lus pour un enregistrement qui attend sa confirmation.
    held: Option<PartBytes>,
}

impl Item {
    fn new(attachment: &dto::Attachment, embedded: bool) -> Self {
        let name = pieces::safe_file_name(attachment.name.as_deref());
        let guess = guess(&name, &attachment.mime);
        let feared = pieces::classify(attachment.name.as_deref(), &[]).danger;
        let light = (1..=THUMB_BYTES).contains(&attachment.size);
        let thumb = if guess == Guess::Image && feared.is_none() && light && !embedded {
            Thumb::Queued
        } else {
            Thumb::None
        };
        Self {
            family: family(&name, &attachment.mime),
            raw: attachment.name.clone(),
            disguised: pieces::hides_characters(attachment.name.as_deref()),
            name,
            size: attachment.size,
            guess,
            feared,
            class: None,
            web: false,
            drawing: false,
            embedded,
            thumb,
            reading: false,
            to_save: false,
            asking: false,
            held: None,
        }
    }

    fn danger(&self) -> Option<Danger> {
        self.class.and_then(|it| it.danger).or(self.feared)
    }

    /// Pourquoi cette pièce ne s'aperçoit pas ; `None` si on peut essayer.
    fn closed(&self) -> Option<String> {
        if let Some(danger) = self.danger()
            // Une page web passe par le chemin des mails : assainie, puis rendue par l'enfant
            // borné. Un SVG est dessiné par le même enfant, qui n'ouvre rien de ce qu'il désigne.
            && danger != Danger::WebPage
        {
            return Some(format!("{}.", danger.reason()));
        }
        if self.size > mailapi::MAX_ATTACHMENT {
            return Some(format!(
                "Trop volumineuse pour l'aperçu ({}).",
                human::bytes(self.size)
            ));
        }
        let readable = match self.class {
            Some(class) => matches!(class.kind, Kind::Image(_) | Kind::Text { .. }),
            None => !matches!(self.guess, Guess::Pdf | Guess::Closed),
        };
        (!readable).then(|| "Pas d'aperçu pour ce type : enregistrer la pièce.".to_owned())
    }

    /// Le type, en un mot : celui des octets s'ils sont lus, sinon celui que le nom laisse croire.
    fn label(&self) -> &'static str {
        match (self.class.map(|it| it.kind), self.guess) {
            _ if self.web => "Page web",
            _ if self.drawing => "Image",
            (Some(Kind::Image(_)), _) | (None, Guess::Image) => "Image",
            (Some(Kind::Text { markup: true }), _) => "Source",
            (Some(Kind::Text { markup: false }), _) | (None, Guess::Text) => "Texte",
            (Some(Kind::Pdf), _) | (None, Guess::Pdf) => "PDF",
            _ if self.danger().is_none() => self.family,
            _ => "Fichier",
        }
    }
}

/// Une image de l'aperçu.
enum Shown {
    Idle,
    Asked,
    Ready(egui::TextureHandle),
}

/// Ce que l'aperçu montre.
enum Content {
    Reading,
    Text(TextPreview),
    /// Une page web. Sa mise en page est dans [`Parts::page`].
    Page {
        web: Box<WebPage>,
        source: TextPreview,
    },
    Image {
        fit: Shown,
        full: Shown,
        original: Option<[u32; 2]>,
    },
    Trouble(String),
}

/// L'aperçu plein volet.
struct Preview {
    part: usize,
    content: Content,
    /// Les octets : pour décoder à une autre taille, et enregistrer sans les redemander.
    bytes: Option<PartBytes>,
    actual_size: bool,
    /// Le texte d'un dessin : ce qu'on montre s'il ne se dessine pas.
    source: Option<TextPreview>,
    /// Un dessin qui contient d'autres images : elles n'y paraissent pas, et l'aperçu le dit.
    holes: bool,
}

/// Un « Tout enregistrer » en cours : une phrase à la fin, au lieu d'une par pièce dont seule la
/// dernière se lisait.
#[derive(Default)]
struct Batch {
    /// Le message et la pièce de ce qui n'est pas réglé.
    waiting: Vec<(i64, usize)>,
    saved: usize,
    folder: Option<std::path::PathBuf>,
    /// Une pièce au moins n'a pas pu porter sa marque de provenance.
    unmarked: bool,
    /// Les échecs, « nom — raison ».
    lost: Vec<String>,
    /// Celles qui attendent une confirmation.
    asked: usize,
}

/// Comment une pièce d'un lot s'est réglée.
enum End<'a> {
    Saved(&'a pieces::Saved),
    Lost(String),
    Asked,
}

impl Batch {
    fn report(&self) -> (Tone, String) {
        let total = self.saved + self.lost.len() + self.asked;
        let of = if self.saved == total {
            String::new()
        } else {
            format!(" sur {total}")
        };
        let mut text = match self.saved {
            0 => format!("Aucune pièce enregistrée{of}"),
            1 => format!("1 pièce{of} enregistrée"),
            many => format!("{many} pièces{of} enregistrées"),
        };
        if let Some(folder) = &self.folder {
            text.push_str(&format!(" dans {}", folder.display()));
        }
        text.push('.');
        match self.asked {
            0 => {}
            1 => text.push_str(" Une attend une confirmation."),
            many => text.push_str(&format!(" {many} attendent une confirmation.")),
        }
        if !self.lost.is_empty() {
            text.push_str(&format!(" Échec : {}.", self.lost.join(" ; ")));
        }
        if cfg!(windows) && self.unmarked {
            text.push_str(
                " Sur ce disque, Windows ne préviendra pas que ces fichiers viennent d'Internet.",
            );
        }
        let tone = match (self.lost.is_empty(), self.asked) {
            (false, _) => Tone::Failed,
            (true, 0) => Tone::Done,
            (true, _) => Tone::Attention,
        };
        (tone, text)
    }
}

/// Un enregistrement demandé et pas fini.
struct Pending {
    id: i64,
    part: usize,
    name: String,
}

/// Une pièce à enregistrer dont on a quitté le message : le geste vaut encore.
struct Orphan {
    id: i64,
    part: usize,
    raw: Option<String>,
}

struct PiecePage(Page);

impl Default for PiecePage {
    fn default() -> Self {
        Self(Page::of(Sheet::Piece))
    }
}

/// Les pièces du message ouvert.
#[derive(Default)]
pub struct Parts {
    id: i64,
    items: Vec<Item>,
    preview: Option<Preview>,
    /// La mise en page de la pièce en aperçu. **Une seule pour toutes** : son billet ne fait
    /// qu'avancer, donc la réponse d'une pièce quittée n'est jamais prise pour celle de la
    /// suivante.
    page: PiecePage,
    /// Le démon ne sait pas rendre d'octets. Vaut pour tous les messages — c'est lui qui est ancien,
    /// pas la pièce — et jusqu'à ce qu'il revienne : voir [`Self::server_is_back`].
    outdated: bool,
    orphans: Vec<Orphan>,
    /// Les enregistrements demandés et pas finis, message par message : on peut en être parti.
    saving: Vec<Pending>,
    /// « Tout enregistrer », jusqu'à ce que sa dernière pièce soit réglée.
    batch: Option<Batch>,
    /// Ce qui n'a pas été enregistré, et pourquoi, jusqu'à ce que la fermeture le lise.
    lost: Vec<String>,
    /// À partir de quand lire des vignettes.
    thumbs_from: Option<Instant>,
    show_embedded: bool,
    asks: Vec<Ask>,
}

const OUTDATED: &str =
    "Le service mailcore est trop ancien pour les pièces jointes : mettez-le à jour.";

impl Parts {
    /// Un autre message, ou plus aucun. `embedded` : les rangs des pièces montrées dans le corps.
    pub fn reset(&mut self, id: i64, attachments: &[dto::Attachment], embedded: &[usize]) {
        for (part, item) in self.items.iter_mut().enumerate() {
            if !item.reading {
                continue;
            }
            if item.to_save {
                self.orphans.push(Orphan {
                    id: self.id,
                    part,
                    raw: item.raw.take(),
                });
            } else {
                self.asks.push(Ask::Cancel { id: self.id, part });
            }
        }
        self.id = id;
        self.items = attachments
            .iter()
            .enumerate()
            .map(|(part, it)| Item::new(it, embedded.contains(&part)))
            .collect();
        let mut left = THUMBS;
        for item in &mut self.items {
            if matches!(item.thumb, Thumb::Queued) {
                if left == 0 || self.outdated {
                    item.thumb = Thumb::None;
                } else {
                    left -= 1;
                }
            }
        }
        self.drop_page();
        self.preview = None;
        self.show_embedded = false;
        self.thumbs_from = Some(Instant::now() + THUMB_DELAY);
    }

    /// Ce que le panneau demande depuis la dernière fois.
    pub fn take_asks(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asks)
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Vrai si l'aperçu remplace le message.
    pub fn is_previewing(&self) -> bool {
        self.preview.is_some()
    }

    /// Vrai tant que cette pièce s'enregistre, ou se lit pour l'être.
    fn is_saving(&self, part: usize) -> bool {
        let here = |it: &Pending| (it.id, it.part) == (self.id, part);
        self.saving.iter().any(here) || self.items.get(part).is_some_and(|it| it.to_save)
    }

    /// Vrai si plus rien n'est attendu.
    pub fn settled(&self) -> bool {
        let preview = match &self.preview {
            None => true,
            Some(preview) => match &preview.content {
                Content::Reading => false,
                Content::Image { fit, .. } => matches!(fit, Shown::Ready(_)),
                Content::Page { web, .. } => {
                    web.refused.is_some() || self.page.0.mode == Mode::Text || self.page.0.settled()
                }
                Content::Text(_) | Content::Trouble(_) => true,
            },
        };
        preview
            && self.items.iter().all(|it| {
                !it.reading && !matches!(it.thumb, Thumb::Queued | Thumb::Reading | Thumb::Decoding)
            })
    }

    /// Lit la vignette suivante, s'il est temps et qu'aucune n'est en route.
    pub fn pump(&mut self, ctx: &egui::Context) {
        let busy = |it: &Item| matches!(it.thumb, Thumb::Reading | Thumb::Decoding);
        if self.items.iter().any(busy) {
            return;
        }
        let Some(part) = self
            .items
            .iter()
            .position(|it| matches!(it.thumb, Thumb::Queued))
        else {
            return;
        };
        let rest = self.thumbs_from.map_or(Duration::ZERO, |from| {
            from.saturating_duration_since(Instant::now())
        });
        if rest.is_zero() {
            self.items[part].thumb = Thumb::Reading;
            self.read(part);
        } else {
            ctx.request_repaint_after(rest);
        }
    }

    /// Demande les octets d'une pièce, si personne ne l'a déjà fait.
    fn read(&mut self, part: usize) {
        let Some(item) = self.items.get_mut(part) else {
            return;
        };
        if !item.reading {
            item.reading = true;
            self.asks.push(Ask::Fetch(Order::Preview {
                id: self.id,
                part,
                name: item.raw.clone(),
            }));
        }
    }

    /// Ouvre l'aperçu d'une pièce.
    pub fn open(&mut self, part: usize) {
        if self.outdated || self.items.get(part).is_none_or(|it| it.closed().is_some()) {
            return;
        }
        self.close();
        self.preview = Some(Preview {
            part,
            content: Content::Reading,
            bytes: None,
            actual_size: false,
            source: None,
            holes: false,
        });
        self.read(part);
    }

    /// Lâche la mise en page de la pièce en aperçu, faite ou à venir.
    fn drop_page(&mut self) {
        let content = self.preview.as_ref().map(|it| &it.content);
        if matches!(content, Some(Content::Page { .. })) {
            self.page.0.reset(false);
            self.asks.push(Ask::ForgetPage);
        }
    }

    /// La mise en page demandée, ou son échec.
    pub fn laid(&mut self, ticket: u64, laid: Result<Laid, mailview::Failure>) {
        self.page.0.arrived(ticket, laid);
    }

    /// Passe de la mise en page à la source, si la pièce en aperçu est une page.
    pub fn switch_page(&mut self) {
        if !self.page_body().is_empty() {
            self.page.0.mode = self.page.0.mode.other();
        }
    }

    /// La page en aperçu, en blocs : ce que ses liens affichent.
    pub fn page_body(&self) -> &[Block] {
        match self.preview.as_ref().map(|it| &it.content) {
            Some(Content::Page { web, .. }) => &web.body,
            _ => &[],
        }
    }

    /// Ferme l'aperçu. Une lecture que plus rien n'attend est arrêtée.
    pub fn close(&mut self) {
        self.drop_page();
        let Some(preview) = self.preview.take() else {
            return;
        };
        if let Some(item) = self.items.get_mut(preview.part)
            && item.reading
            && !item.to_save
            && !matches!(item.thumb, Thumb::Reading)
        {
            item.reading = false;
            self.asks.push(Ask::Cancel {
                id: self.id,
                part: preview.part,
            });
        }
    }

    /// La première pièce qui s'aperçoit.
    pub fn open_first(&mut self) {
        if let Some(part) = self.items.iter().position(|it| it.closed().is_none()) {
            self.open(part);
        }
    }

    /// L'aperçu suivant ou précédent, dans l'ordre du message, sans faire le tour.
    pub fn step(&mut self, forward: bool) {
        let Some(at) = self.preview.as_ref().map(|it| it.part) else {
            return;
        };
        let next = if forward {
            (at + 1..self.items.len()).find(|&it| self.items[it].closed().is_none())
        } else {
            (0..at).rev().find(|&it| self.items[it].closed().is_none())
        };
        if let Some(next) = next {
            self.open(next);
        }
    }

    /// Enregistrer la pièce en aperçu.
    pub fn save_previewed(&mut self) {
        if let Some(part) = self.preview.as_ref().map(|it| it.part) {
            self.save(part);
        }
    }

    /// Demande un enregistrement. Une pièce dangereuse **demande d'abord** ; une pièce qu'on n'a
    /// pas lue se lit d'abord, pour savoir si elle l'est.
    pub fn save(&mut self, part: usize) {
        if self.outdated {
            return;
        }
        let Some(item) = self.items.get_mut(part) else {
            return;
        };
        let here = |it: &Pending| (it.id, it.part) == (self.id, part);
        if item.to_save || self.saving.iter().any(here) {
            return;
        }
        if item.class.is_none() && item.feared.is_none() {
            item.to_save = true;
            self.read(part);
        } else if !self.ask_first(part) {
            self.write(part);
        }
    }

    /// Pose la question si la pièce est dangereuse. Rend faux si elle ne l'est pas.
    pub fn ask_first(&mut self, part: usize) -> bool {
        let Some(item) = self.items.get_mut(part) else {
            return false;
        };
        item.asking = item.danger().is_some();
        item.asking
    }

    /// Toutes les pièces du panneau. Les dangereuses attendent chacune sa confirmation.
    fn save_all(&mut self) {
        for part in 0..self.items.len() {
            if self.items[part].embedded {
                continue;
            }
            self.save(part);
            let batch = self.batch.get_or_insert_default();
            if !batch.waiting.contains(&(self.id, part)) {
                batch.waiting.push((self.id, part));
            }
        }
        // Après : réglée au passage, la première viderait le lot, et le bilan partirait sans les
        // autres.
        for part in 0..self.items.len() {
            if self.items[part].asking {
                self.settle(self.id, part, End::Asked);
            }
        }
    }

    /// Règle une pièce d'un lot, et dit le bilan à la dernière. Rend faux si elle n'est d'aucun
    /// lot : elle se dit alors seule.
    fn settle(&mut self, id: i64, part: usize, end: End<'_>) -> bool {
        let Some(batch) = &mut self.batch else {
            return false;
        };
        let Some(at) = batch.waiting.iter().position(|it| *it == (id, part)) else {
            return false;
        };
        batch.waiting.swap_remove(at);
        match end {
            End::Saved(saved) => {
                batch.saved += 1;
                batch.unmarked |= !saved.marked;
                batch.folder = saved.path.parent().map(std::path::Path::to_owned);
            }
            End::Lost(why) => batch.lost.push(why),
            End::Asked => batch.asked += 1,
        }
        if batch.waiting.is_empty()
            && let Some(batch) = self.batch.take()
        {
            let (tone, text) = batch.report();
            self.asks.push(Ask::Say(tone, text));
        }
        true
    }

    /// L'enregistrement lui-même. **Rien n'appelle ceci sans avoir passé [`Self::save`] ou la
    /// confirmation.**
    fn write(&mut self, part: usize) {
        let previewed = self
            .preview
            .as_ref()
            .filter(|it| it.part == part)
            .and_then(|it| it.bytes.clone());
        let Some(item) = self.items.get_mut(part) else {
            return;
        };
        item.asking = false;
        self.saving.push(Pending {
            id: self.id,
            part,
            name: item.name.clone(),
        });
        self.asks.push(Ask::Fetch(Order::Save {
            id: self.id,
            part,
            name: item.raw.clone(),
            known: item.held.take().or(previewed),
        }));
    }

    /// Une réponse de `crate::fetching`.
    pub fn arrived(&mut self, id: i64, part: usize, outcome: Outcome) {
        // Un enregistrement se dit toujours, même si on regarde autre chose : le fichier est là.
        if let Outcome::Saved(saved) = &outcome
            && !self.settle(id, part, End::Saved(saved))
        {
            let mut text = format!("Enregistrée : {}", saved.path.display());
            if cfg!(windows) && !saved.marked {
                text.push_str(
                    " — sur ce disque, Windows ne préviendra pas que le fichier vient d'Internet",
                );
            }
            self.asks.push(Ask::Say(Tone::Done, text));
        }
        // Son échec aussi, et il se dit même si on a quitté le message.
        let saved = match &outcome {
            Outcome::Saved(_) => true,
            Outcome::Failed {
                reason,
                saving: true,
                message,
            } => {
                let name = self
                    .saving
                    .iter()
                    .find(|it| (it.id, it.part) == (id, part))
                    .map(|it| format!("{} — {message}", it.name));
                self.lost.extend(name.clone());
                let told =
                    self.settle(id, part, End::Lost(name.unwrap_or_else(|| message.clone())));
                if !told && *reason != Reason::Cancelled {
                    self.asks.push(Ask::Say(Tone::Failed, message.clone()));
                }
                if *reason == Reason::Outdated {
                    self.server_is_outdated();
                }
                true
            }
            _ => false,
        };
        if saved {
            self.saving.retain(|it| (it.id, it.part) != (id, part));
            return;
        }
        if let Some(at) = self
            .orphans
            .iter()
            .position(|it| (it.id, it.part) == (id, part))
        {
            let cancelled = matches!(
                outcome,
                Outcome::Failed {
                    reason: Reason::Cancelled,
                    ..
                }
            );
            if cancelled {
                return;
            }
            let orphan = self.orphans.swap_remove(at);
            // Le même message rouvert attend peut-être la même lecture : il n'y en a qu'une, donc
            // qu'une réponse, et elle sert aux deux. S'il doit aussi l'enregistrer, il s'en charge.
            let item = self.items.get(part).filter(|_| id == self.id);
            if item.is_none_or(|it| !it.reading) {
                self.finish_orphan(orphan, outcome);
                return;
            }
            if item.is_some_and(|it| !it.to_save) {
                self.finish_orphan(orphan, outcome.clone());
            }
        }
        // Un message quitté : rien de lui ne s'affiche.
        if id != self.id || part >= self.items.len() {
            return;
        }
        match outcome {
            Outcome::Read(piece) => self.was_read(part, *piece),
            Outcome::Failed {
                reason, message, ..
            } => self.failed(part, reason, &message),
            Outcome::Saved(_) | Outcome::Inline { .. } => {}
        }
    }

    fn finish_orphan(&mut self, orphan: Orphan, outcome: Outcome) {
        let name = pieces::safe_file_name(orphan.raw.as_deref());
        match outcome {
            Outcome::Read(piece) => match piece.class.danger {
                None => {
                    self.saving.push(Pending {
                        id: orphan.id,
                        part: orphan.part,
                        name,
                    });
                    self.asks.push(Ask::Fetch(Order::Save {
                        id: orphan.id,
                        part: orphan.part,
                        name: orphan.raw,
                        known: Some(piece.bytes),
                    }));
                }
                Some(danger) => {
                    let why = format!("{name} — à confirmer : {}", danger.reason());
                    self.lost.push(why.clone());
                    if self.settle(orphan.id, orphan.part, End::Lost(why)) {
                        return;
                    }
                    self.asks.push(Ask::Say(
                        Tone::Attention,
                        format!(
                            "« {name} » n'a pas été enregistrée. {}. Rouvrez le message pour confirmer.",
                            danger.reason()
                        ),
                    ));
                }
            },
            Outcome::Failed { message, .. } => {
                let why = format!("{name} — {message}");
                self.lost.push(why.clone());
                if self.settle(orphan.id, orphan.part, End::Lost(why)) {
                    return;
                }
                self.asks
                    .push(Ask::Say(Tone::Failed, format!("« {name} » : {message}")));
            }
            Outcome::Saved(_) | Outcome::Inline { .. } => {}
        }
    }

    fn was_read(&mut self, part: usize, piece: Piece) {
        let Piece {
            bytes,
            class,
            text,
            drawing,
            page,
        } = piece;
        let id = self.id;
        let item = &mut self.items[part];
        item.reading = false;
        item.class = Some(class);
        item.web = page.is_some();
        item.drawing = drawing;
        if matches!(item.thumb, Thumb::Reading) {
            if matches!(class.kind, Kind::Image(_)) {
                item.thumb = Thumb::Decoding;
                self.asks.push(Ask::Decode {
                    key: Picture {
                        id,
                        part,
                        usage: Use::Thumb,
                    },
                    bytes: bytes.clone(),
                    max_side: THUMB_PIXELS,
                });
            } else {
                // Une « photo » qui n'en est pas une : la ligne de la pièce dit ce qu'elle est.
                item.thumb = Thumb::None;
            }
        }
        if std::mem::take(&mut item.to_save) {
            item.held = Some(bytes.clone());
            if let Some(danger) = item.danger() {
                item.asking = true;
                self.lost
                    .push(format!("{} — à confirmer : {}", item.name, danger.reason()));
                self.settle(id, part, End::Asked);
            } else {
                self.write(part);
            }
        }
        if let Some(preview) = &mut self.preview
            && preview.part == part
            && matches!(preview.content, Content::Reading)
        {
            let closed = self.items[part].closed();
            preview.content = match (closed, class.kind, text) {
                (Some(why), ..) => Content::Trouble(why),
                (None, Kind::Text { .. }, source) if drawing => {
                    preview.source = source;
                    preview.holes = bytes.0.windows(6).any(|it| it == b"<image");
                    Content::Image {
                        fit: Shown::Idle,
                        full: Shown::Idle,
                        original: None,
                    }
                }
                (None, Kind::Text { .. }, Some(source)) => match page {
                    Some(web) => Content::Page { web, source },
                    None => Content::Text(source),
                },
                (None, Kind::Image(_), _) => Content::Image {
                    fit: Shown::Idle,
                    full: Shown::Idle,
                    original: None,
                },
                _ => Content::Trouble("Aperçu impossible.".to_owned()),
            };
            preview.bytes = Some(bytes);
        }
    }

    /// Des enregistrements en route, sans fil ni fichier.
    #[cfg(test)]
    pub(crate) fn pretend_saving(&mut self, id: i64, names: &[&str]) {
        let all = names.iter().enumerate();
        self.saving.extend(all.map(|(part, name)| Pending {
            id,
            part,
            name: (*name).to_owned(),
        }));
    }

    /// Le démon s'est coupé puis revient, peut-être mis à jour : la prochaine pièce demandée le dira.
    pub fn server_is_back(&mut self) {
        self.outdated = false;
    }

    #[cfg(test)]
    pub(crate) fn is_outdated(&self) -> bool {
        self.outdated
    }

    fn server_is_outdated(&mut self) {
        self.outdated = true;
        for item in &mut self.items {
            if !matches!(item.thumb, Thumb::Ready(_)) {
                item.thumb = Thumb::None;
            }
            item.asking = false;
        }
    }

    /// Combien d'enregistrements ne sont pas finis, message quitté ou non.
    pub fn saving(&self) -> usize {
        let reading = self.items.iter().filter(|it| it.to_save).count();
        self.saving.len() + self.orphans.len() + reading
    }

    /// Leurs noms, tels qu'on les montre.
    pub fn saving_names(&self) -> Vec<String> {
        let written = self.saving.iter().map(|it| it.name.clone());
        let read = self.items.iter().filter(|it| it.to_save);
        let left = self.orphans.iter();
        written
            .chain(read.map(|it| it.name.clone()))
            .chain(left.map(|it| pieces::safe_file_name(it.raw.as_deref())))
            .collect()
    }

    /// Ce qui n'a pas pu être enregistré depuis le dernier appel, avec sa raison.
    pub fn take_lost(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lost)
    }

    fn failed(&mut self, part: usize, reason: Reason, message: &str) {
        // Un renoncement vient de nous, et une nouvelle demande peut déjà être en route.
        if reason == Reason::Cancelled {
            return;
        }
        if reason == Reason::Outdated {
            self.server_is_outdated();
        }
        let item = &mut self.items[part];
        item.reading = false;
        if matches!(item.thumb, Thumb::Reading) {
            item.thumb = Thumb::Broken;
        }
        if std::mem::take(&mut item.to_save) {
            let why = format!("{} — {message}", item.name);
            self.lost.push(why.clone());
            let said = format!("« {} » n'a pas été enregistrée : {message}", item.name);
            if !self.settle(self.id, part, End::Lost(why)) {
                self.asks.push(Ask::Say(Tone::Failed, said));
            }
        }
        if let Some(preview) = &mut self.preview
            && preview.part == part
        {
            preview.content = Content::Trouble(format!("Aperçu impossible : {message}."));
        }
    }

    /// Une image décodée, ou son refus.
    pub fn decoded(
        &mut self,
        ctx: &egui::Context,
        key: Picture,
        decoded: Result<Decoded, mailview::Failure>,
    ) {
        if key.id != self.id {
            return;
        }
        let Some(item) = self.items.get_mut(key.part) else {
            return;
        };
        let texture = |it: &Decoded| {
            ctx.load_texture("piece", it.image.clone(), egui::TextureOptions::LINEAR)
        };
        if key.usage == Use::Thumb {
            item.thumb = decoded.map_or(Thumb::Broken, |it| Thumb::Ready(texture(&it)));
            return;
        }
        let Some(preview) = self.preview.as_mut().filter(|it| it.part == key.part) else {
            return;
        };
        match decoded {
            Ok(decoded) => {
                if let Content::Image {
                    fit,
                    full,
                    original,
                } = &mut preview.content
                {
                    *original = Some(decoded.original);
                    let slot = if key.usage == Use::Fit { fit } else { full };
                    *slot = Shown::Ready(texture(&decoded));
                }
            }
            Err(failure) => preview.content = Content::Trouble(failure.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Le dessin
// ---------------------------------------------------------------------------------------------

/// Un geste dans le panneau.
enum Gesture {
    Open(usize),
    Save(usize),
    Confirm(usize),
    Refuse(usize),
    SaveAll,
    ToggleEmbedded,
}

impl Parts {
    /// Le panneau, entre l'en-tête et le corps.
    pub fn panel(&mut self, ui: &mut egui::Ui) {
        if self.items.is_empty() {
            return;
        }
        let mut gesture = None;
        ui.scope(|ui| {
            // La colonne du texte : le cadre ne la dépasse pas.
            ui.set_max_width(ui.available_width().min(crate::app::READ_MEASURE));
            ui.spacing_mut().interact_size.y = ROW;
            ui.spacing_mut().button_padding.x = 14.0;
            if self.outdated {
                ui.colored_label(theme::warn(ui.ctx()), OUTDATED);
            }
            self.strip(ui, &mut gesture);
            self.rows(ui, &mut gesture);
            self.together(ui, &mut gesture);
        });
        match gesture {
            Some(Gesture::Open(part)) => self.open(part),
            Some(Gesture::Save(part)) => self.save(part),
            Some(Gesture::Confirm(part)) => self.write(part),
            Some(Gesture::Refuse(part)) => self.refuse(part),
            Some(Gesture::SaveAll) => self.save_all(),
            Some(Gesture::ToggleEmbedded) => self.show_embedded = !self.show_embedded,
            None => {}
        }
    }

    /// Échap répond non à toutes les questions posées. Rend faux s'il n'y en avait pas.
    pub fn refuse_all(&mut self) -> bool {
        let asked = self.items.iter().any(|it| it.asking);
        for part in 0..self.items.len() {
            self.refuse(part);
        }
        asked
    }

    fn refuse(&mut self, part: usize) {
        if let Some(item) = self.items.get_mut(part) {
            item.asking = false;
            item.held = None;
        }
    }

    /// Ce qui vaut pour toutes : les regarder l'une après l'autre, les enregistrer ensemble.
    fn together(&self, ui: &mut egui::Ui, gesture: &mut Option<Gesture>) {
        let tiles = self.items.iter().filter(|it| self.is_tile(it)).count();
        let first = self.items.iter().position(|it| self.is_tile(it));
        let listed = self.items.iter().filter(|it| !it.embedded);
        let (count, size) = listed.fold((0, 0), |(n, size), it| (n + 1, size + it.size));
        if tiles == 0 && count < 2 {
            return;
        }
        ui.horizontal(|ui| {
            let see = match tiles {
                1 => "Voir l'image".to_owned(),
                many => format!("Voir les {many} images"),
            };
            if let Some(first) = first
                && ui.button(see).clicked()
            {
                *gesture = Some(Gesture::Open(first));
            }
            // Seule, une image s'enregistre aussi d'ici : elle n'a pas de ligne.
            let label = if count > 1 {
                "Tout enregistrer"
            } else {
                "Enregistrer"
            };
            let busy = count == 1 && first.is_some_and(|it| self.is_saving(it));
            if ui
                .add_enabled(!self.outdated && !busy, egui::Button::new(label))
                .on_hover_text(format!(
                    "Dans le dossier Téléchargements ({})",
                    human::bytes(size)
                ))
                .on_disabled_hover_text(if self.outdated { OUTDATED } else { "En cours" })
                .clicked()
            {
                *gesture = match first {
                    Some(only) if count == 1 => Some(Gesture::Save(only)),
                    _ => Some(Gesture::SaveAll),
                };
            }
        });
        ui.add_space(6.0);
    }

    /// Une image qui se montre par sa vignette, et n'a donc pas de ligne. Ce qui porte un
    /// avertissement en garde une : il se lit avant tout geste.
    fn is_tile(&self, item: &Item) -> bool {
        !self.outdated
            && !matches!(item.thumb, Thumb::None | Thumb::Broken)
            && item.danger().is_none()
            && !item.disguised
    }

    /// Les vignettes, sur une ligne qui défile de côté.
    fn strip(&self, ui: &mut egui::Ui, gesture: &mut Option<Gesture>) {
        let shown = |it: &&(usize, &Item)| self.is_tile(it.1);
        let tiles: Vec<(usize, &Item)> = self.items.iter().enumerate().collect();
        if !tiles.iter().any(|it| shown(&it)) {
            return;
        }
        egui::ScrollArea::horizontal()
            .id_salt("vignettes")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                ui.horizontal(|ui| {
                    for (part, item) in tiles.iter().filter(shown) {
                        if thumbnail(ui, item).clicked() {
                            *gesture = Some(Gesture::Open(*part));
                        }
                    }
                });
            });
        ui.add_space(4.0);
    }

    fn rows(&self, ui: &mut egui::Ui, gesture: &mut Option<Gesture>) {
        let embedded = self.items.iter().filter(|it| it.embedded).count();
        let mut list = |ui: &mut egui::Ui, embedded: bool| {
            for (part, item) in self.items.iter().enumerate() {
                if item.embedded == embedded && !self.is_tile(item) {
                    self.row(ui, part, item, gesture);
                }
            }
        };
        let rows = self.items.iter();
        let rows = rows.filter(|it| !it.embedded && !self.is_tile(it)).count();
        if rows > ROWS_SHOWN {
            #[allow(clippy::cast_precision_loss)]
            egui::ScrollArea::vertical()
                .id_salt("pieces")
                .max_height(BOX * ROWS_SHOWN as f32 + BOX / 2.0)
                .show(ui, |ui| list(ui, false));
        } else {
            list(ui, false);
        }
        if embedded > 0 {
            let label = format!(
                "{} {embedded} image{} du message",
                if self.show_embedded { "−" } else { "+" },
                if embedded > 1 { "s" } else { "" }
            );
            let toggled = ui
                .add(theme::quiet(
                    ui,
                    egui::RichText::new(label).size(12.0),
                    true,
                ))
                .clicked();
            if self.show_embedded {
                egui::ScrollArea::vertical()
                    .id_salt("incorporees")
                    .max_height(BOX * 3.0)
                    .show(ui, |ui| list(ui, true));
            }
            if toggled {
                *gesture = Some(Gesture::ToggleEmbedded);
            }
        }
    }

    /// Une pièce, dans son cadre.
    fn row(&self, ui: &mut egui::Ui, part: usize, item: &Item, gesture: &mut Option<Gesture>) {
        let danger = item.danger();
        egui::Frame::new()
            .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.set_height(ROW);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // La question a ses propres boutons, plus bas.
                        if !item.asking && self.save_button(ui, part, "Enregistrer").clicked() {
                            *gesture = Some(Gesture::Save(part));
                        }
                        let closed = item.closed();
                        if closed.is_none()
                            && ui
                                .add_enabled(!self.outdated, egui::Button::new("Aperçu"))
                                .on_disabled_hover_text(OUTDATED)
                                .clicked()
                        {
                            *gesture = Some(Gesture::Open(part));
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            named(ui, item, danger.is_some());
                        });
                    });
                });
                if item.disguised {
                    caution(ui, DISGUISED);
                }
                if let Some(danger) = danger {
                    caution(ui, danger.reason());
                    if item.asking {
                        confirmation(ui, (self.id, part, "liste"), gesture);
                    }
                }
            });
        ui.add_space(BOX - ROW - 12.0 - 2.0);
    }

    fn save_button(&self, ui: &mut egui::Ui, part: usize, label: &str) -> egui::Response {
        let item = &self.items[part];
        let busy = self.is_saving(part);
        let label = match (busy, item.danger()) {
            (true, _) => "Enregistrement…".to_owned(),
            // Les points : le clic ne fait pas l'enregistrement, il pose une question.
            (false, Some(_)) => format!("{label}…"),
            (false, None) => label.to_owned(),
        };
        // Ce qu'on déconseille ne se présente pas comme un bouton.
        let ready = !self.outdated && !busy && !item.asking;
        let button = if item.danger().is_some() {
            ui.add_enabled(ready, theme::link(ui, &label))
        } else {
            ui.add_enabled(ready, egui::Button::new(label))
        };
        button
            .on_hover_text("Dans le dossier Téléchargements, sans rien remplacer")
            .on_disabled_hover_text(if self.outdated { OUTDATED } else { "En cours" })
    }

    /// L'aperçu, à la place du message. Rend le lien choisi dans une page, qui ne s'ouvre pas ici.
    ///
    /// `names` nomme les liens d'une page, d'après ses blocs.
    pub fn preview(
        &mut self,
        ui: &mut egui::Ui,
        names: impl FnOnce(&[Link], &[Block]) -> Vec<String>,
    ) -> Option<String> {
        let mut preview = self.preview.take()?;
        let part = preview.part;
        let mut gesture = None;
        let mut close = false;
        let mut step = None;
        let mut followed = None;
        self.preview_bar(ui, &mut preview, &mut gesture, &mut close, &mut step);
        ui.separator();
        if let Some(item) = self.items.get(part)
            && let Some(danger) = item.danger()
        {
            if item.asking {
                caution(ui, danger.reason());
                confirmation(ui, (self.id, part, "aperçu"), &mut gesture);
            } else {
                caution(ui, danger.reason());
            }
            ui.add_space(4.0);
        }
        // L'avertissement est au-dessus, hors de ce qui défile : la page ne peut ni le couvrir ni
        // le pousser.
        if let Content::Page { web, source } = &preview.content {
            let page = &mut self.page.0;
            let (job, link) = web_page(ui, (self.id, part), web, source, page, names);
            followed = link;
            if let Some(job) = job {
                self.asks.push(Ask::LayOut(job));
                // Les demandes sont servies à l'image suivante.
                ui.ctx().request_repaint();
            }
        }
        let wanted = content(ui, &mut preview);
        if let Some((usage, max_side)) = wanted
            && let Some(bytes) = &preview.bytes
        {
            self.asks.push(Ask::Decode {
                key: Picture {
                    id: self.id,
                    part,
                    usage,
                },
                bytes: bytes.clone(),
                max_side,
            });
        }
        self.preview = Some(preview);
        match gesture {
            Some(Gesture::Save(part)) => self.save(part),
            Some(Gesture::Confirm(part)) => self.write(part),
            Some(Gesture::Refuse(part)) => self.refuse(part),
            _ => {}
        }
        if close {
            self.close();
        } else if let Some(forward) = step {
            self.step(forward);
        }
        followed
    }

    fn preview_bar(
        &mut self,
        ui: &mut egui::Ui,
        preview: &mut Preview,
        gesture: &mut Option<Gesture>,
        close: &mut bool,
        step: &mut Option<bool>,
    ) {
        let part = preview.part;
        if self.items.get(part).is_none() {
            return;
        }
        ui.horizontal(|ui| {
            ui.set_height(ROW);
            let back = egui::Button::new("← Retour au message");
            if ui.add(back).clicked() {
                *close = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self
                    .save_button(ui, part, "Enregistrer")
                    .on_hover_text(format!("Touche {}", SAVE_KEY.name()))
                    .clicked()
                {
                    *gesture = Some(Gesture::Save(part));
                }
                let open = |it: &Item| it.closed().is_none();
                let after = self.items[part + 1..].iter().any(open);
                let before = self.items[..part].iter().any(open);
                if before || after {
                    // De droite à gauche : le bouton « suivant » se pose en premier.
                    let next = ui.add_enabled(after, egui::Button::new("→"));
                    if next.on_hover_text("Pièce suivante").clicked() {
                        *step = Some(true);
                    }
                    let previous = ui.add_enabled(before, egui::Button::new("←"));
                    if previous.on_hover_text("Pièce précédente").clicked() {
                        *step = Some(false);
                    }
                }
                if matches!(&preview.content, Content::Page { web, .. } if web.refused.is_none()) {
                    let choices = crate::page::PIECE_CHOICES;
                    crate::page::switch(ui, &mut self.page.0.mode, choices, LAYOUT_KEY.name());
                }
                if let Content::Image {
                    original: Some([width, height]),
                    ..
                } = &preview.content
                {
                    let label = if preview.actual_size {
                        "Ajuster"
                    } else {
                        "100 %"
                    };
                    if ui
                        .button(label)
                        .on_hover_text(format!("{width} × {height} pixels"))
                        .clicked()
                    {
                        preview.actual_size = !preview.actual_size;
                    }
                }
            });
        });
        ui.horizontal(|ui| named(ui, &self.items[part], true));
    }
}

/// Le nom, coupé **au milieu** pour garder l'extension, puis le type et la taille.
fn named(ui: &mut egui::Ui, item: &Item, strong: bool) {
    let meta = format!("{} · {}", item.label(), human::bytes(item.size));
    let font = egui::TextStyle::Body.resolve(ui.style());
    let width = |ui: &egui::Ui, text: &str, font: egui::FontId| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), font, egui::Color32::BLACK)
            .size()
            .x
    };
    let beside = width(ui, &meta, egui::FontId::proportional(12.0));
    let room = ui.available_width() - beside - ui.spacing().item_spacing.x * 2.0;
    let fits = |text: &str| width(ui, text, font.clone()) <= room;
    let shown = elided(&item.name, fits);
    let text = egui::RichText::new(&shown);
    let text = if strong { text.strong() } else { text };
    let label = ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend));
    if shown != item.name {
        label.on_hover_text(&item.name);
    }
    ui.label(egui::RichText::new(meta).weak().size(12.0));
}

/// Coupe au milieu ce qui ne tient pas. L'extension reste : c'est elle qu'il faut lire.
fn elided(name: &str, fits: impl Fn(&str) -> bool) -> String {
    if fits(name) {
        return name.to_owned();
    }
    let chars: Vec<char> = name.chars().collect();
    let cut = |kept: usize| -> String {
        // Un tiers au bout, et jamais moins que l'extension et quelques lettres.
        let tail = (kept / 3).max(8).min(kept);
        chars[..kept - tail]
            .iter()
            .copied()
            .chain(['…'])
            .chain(chars[chars.len() - tail..].iter().copied())
            .collect()
    };
    let (mut low, mut high) = (8.min(chars.len()), chars.len());
    while low + 1 < high {
        let middle = usize::midpoint(low, high);
        if fits(&cut(middle)) {
            low = middle;
        } else {
            high = middle;
        }
    }
    cut(low)
}

const DISGUISED: &str = "Le nom reçu contenait des caractères invisibles, qui le faisaient lire \
                         autrement. Ils sont retirés.";

fn caution(ui: &mut egui::Ui, reason: &str) {
    let text = egui::RichText::new(format!("⚠ {reason}"))
        .color(theme::warn(ui.ctx()))
        .size(theme::BODY_SIZE);
    ui.add(egui::Label::new(text).wrap());
}

/// La question, sous l'avertissement. Rien n'y répond qu'un clic, et le bouton est le refus.
fn confirmation(ui: &mut egui::Ui, key: (i64, usize, &str), gesture: &mut Option<Gesture>) {
    let part = key.1;
    ui.horizontal(|ui| {
        ui.set_height(ROW + 6.0);
        let ink = ui.visuals().strong_text_color();
        ui.label(egui::RichText::new("L'enregistrer ?").color(ink));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let anyway = theme::link(ui, "Enregistrer quand même");
            if crate::settle::press(ui, key, anyway) {
                *gesture = Some(Gesture::Confirm(part));
            }
            if ui.button("Ne pas enregistrer").clicked() {
                *gesture = Some(Gesture::Refuse(part));
            }
        });
    });
}

/// Le rectangle d'une image contenue dans un cadre, sans l'agrandir ni la recadrer.
fn contained(image: egui::Vec2, frame: egui::Rect) -> egui::Rect {
    let scale = (frame.width() / image.x.max(1.0))
        .min(frame.height() / image.y.max(1.0))
        .min(1.0);
    egui::Rect::from_center_size(frame.center(), image * scale)
}

const WHOLE: egui::Rect = egui::Rect {
    min: egui::Pos2::ZERO,
    max: egui::pos2(1.0, 1.0),
};

/// Une vignette : sa case est réservée avant que l'image n'arrive, rien ne saute.
fn thumbnail(ui: &mut egui::Ui, item: &Item) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(THUMB + egui::vec2(0.0, 18.0), egui::Sense::click());
    let frame = egui::Rect::from_min_size(rect.min, THUMB);
    let visuals = ui.style().interact(&response);
    let (fill, stroke) = (ui.visuals().extreme_bg_color, visuals.bg_stroke);
    ui.painter().rect_filled(frame, 0, fill);
    match &item.thumb {
        Thumb::Ready(texture) => {
            // En pixels d'écran : une petite image ne s'étale pas.
            let size = texture.size_vec2() / 2.0;
            let size = if texture.size()[0] < THUMB_PIXELS as usize
                && texture.size()[1] < THUMB_PIXELS as usize
            {
                texture.size_vec2()
            } else {
                size.max(egui::vec2(1.0, 1.0))
            };
            let at = contained(size, frame.shrink(1.0));
            ui.painter().rect_filled(at, 0, egui::Color32::WHITE);
            ui.painter()
                .image(texture.id(), at, WHOLE, egui::Color32::WHITE);
        }
        state => {
            let text = if matches!(state, Thumb::Broken) {
                "Illisible"
            } else {
                "Lecture…"
            };
            ui.painter().text(
                frame.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(11.0),
                ui.visuals().weak_text_color(),
            );
        }
    }
    if response.is_pointer_button_down_on()
        && let Some(tint) = theme::row_ground(ui.ctx(), true, true, true)
    {
        ui.painter().rect_filled(frame, 0, tint.gamma_multiply(0.5));
    }
    let border = if response.hovered() {
        egui::Stroke::new(1.0, theme::accent(ui.ctx()))
    } else if stroke.width > 0.0 {
        stroke
    } else {
        ui.visuals().widgets.noninteractive.bg_stroke
    };
    ui.painter()
        .rect_stroke(frame, 0, border, egui::StrokeKind::Inside);
    let font = egui::FontId::proportional(12.0);
    let color = ui.visuals().text_color();
    let measure = |text: &str| {
        ui.painter()
            .layout_no_wrap(text.to_owned(), font.clone(), color)
            .size()
            .x
            <= THUMB.x
    };
    ui.painter().text(
        frame.left_bottom() + egui::vec2(0.0, 2.0),
        egui::Align2::LEFT_TOP,
        elided(&item.name, measure),
        font.clone(),
        color,
    );
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Aperçu de {}", item.name),
        )
    });
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(&item.name)
}

/// Une page web jointe, ou sa source. Rend la mise en page à demander et le lien choisi.
fn web_page(
    ui: &mut egui::Ui,
    key: (i64, usize),
    web: &WebPage,
    source: &TextPreview,
    page: &mut Page,
    names: impl FnOnce(&[Link], &[Block]) -> Vec<String>,
) -> (Option<PageJob>, Option<String>) {
    if page.mode == Mode::Text {
        show_text(ui, source);
        return (None, None);
    }
    let refused = web.refused.map(str::to_owned);
    if let Some(why) = refused.or_else(|| page.trouble().map(|it| it.to_string())) {
        let text = format!("Mise en page impossible, source affichée. {why}");
        ui.colored_label(theme::warn(ui.ctx()), text);
        show_text(ui, source);
        return (None, None);
    }
    // Mesuré hors de ce qui défile, comme dans le lecteur.
    let available = ui.available_width() - ui.spacing().scroll.allocated_width();
    let job = page.request(ui.ctx(), &web.html, available);
    if !page.is_shown() {
        ui.weak("Mise en page…");
        return (job, None);
    }
    if web.truncated || page.is_truncated() {
        ui.colored_label(
            theme::warn(ui.ctx()),
            "Page tronquée : sa fin n'est pas affichée.",
        );
    }
    let mut missing = match web.blocked_images {
        0 => String::new(),
        1 => "Une image distante n'est pas chargée. ".to_owned(),
        many => format!("{many} images distantes ne sont pas chargées. "),
    };
    if web.unstyled {
        missing.push_str("La présentation d'origine n'est pas reproduite.");
    }
    if !missing.is_empty() {
        ui.weak(missing.trim_end());
    }
    ui.add_space(4.0);
    let link = egui::ScrollArea::vertical()
        .id_salt(("page", key))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // La place du trait du haut, que le défilement couperait.
            ui.add_space(1.0);
            page.show(ui, |links| names(links, &web.body))
        })
        .inner;
    (job, link)
}

/// Le contenu de l'aperçu, hors page web. Rend l'image qu'il faudrait décoder, et à quelle taille.
fn content(ui: &mut egui::Ui, preview: &mut Preview) -> Option<(Use, u32)> {
    match &mut preview.content {
        Content::Reading => {
            ui.weak("Lecture…");
            None
        }
        Content::Trouble(why) => {
            ui.colored_label(theme::warn(ui.ctx()), why.as_str());
            if let Some(source) = &preview.source {
                show_text(ui, source);
            }
            None
        }
        Content::Text(text) => {
            show_text(ui, text);
            None
        }
        Content::Page { .. } => None,
        Content::Image {
            fit,
            full,
            original,
        } => {
            if preview.holes {
                ui.weak("Ce dessin contient des images qui ne sont pas affichées.");
            }
            let room = ui.available_size();
            let density = ui.pixels_per_point();
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let side = ui
                .input(|it| it.max_texture_side)
                .min(mailview::MAX_SIDE as usize) as u32;
            let (usage, slot) = if preview.actual_size {
                (Use::Full, &mut *full)
            } else {
                (Use::Fit, &mut *fit)
            };
            let idle = matches!(slot, Shown::Idle);
            if idle {
                *slot = Shown::Asked;
            }
            let mut wanted = None;
            if idle {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let pane = (room.max_elem() * density).ceil().clamp(64.0, 65_536.0) as u32;
                wanted = Some((
                    usage,
                    if preview.actual_size {
                        side
                    } else {
                        pane.min(side)
                    },
                ));
            }
            // En attendant les pixels du 100 %, l'image ajustée reste.
            let best = if preview.actual_size { &*full } else { &*fit };
            let texture = match (best, &*fit) {
                (Shown::Ready(texture), _) | (_, Shown::Ready(texture)) => Some(texture),
                _ => None,
            };
            match (texture, *original) {
                (Some(texture), Some(original)) => {
                    if show_image(ui, texture, original, preview.actual_size) {
                        preview.actual_size = !preview.actual_size;
                    }
                }
                _ => {
                    ui.weak("Lecture…");
                }
            }
            wanted
        }
    }
}

/// L'image, ajustée au volet ou à un pixel pour un pixel. Rend vrai si on a cliqué dessus.
#[allow(clippy::cast_precision_loss)]
fn show_image(
    ui: &mut egui::Ui,
    texture: &egui::TextureHandle,
    [width, height]: [u32; 2],
    actual_size: bool,
) -> bool {
    let natural = egui::vec2(width as f32, height as f32) / ui.pixels_per_point();
    let paint = |ui: &egui::Ui, at: egui::Rect| {
        // Une image transparente se lit sur du blanc, dans les deux thèmes.
        ui.painter().rect_filled(at, 0, egui::Color32::WHITE);
        ui.painter()
            .image(texture.id(), at, WHOLE, egui::Color32::WHITE);
    };
    if actual_size {
        egui::ScrollArea::both()
            .id_salt("image")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let (rect, response) = ui.allocate_exact_size(natural, egui::Sense::click());
                paint(ui, rect);
                pictured(
                    ui,
                    rect,
                    &response,
                    "Image, cliquer pour l'ajuster au volet",
                );
                response
                    .on_hover_cursor(egui::CursorIcon::ZoomOut)
                    .clicked()
            })
            .inner
    } else {
        let (frame, _) = ui.allocate_exact_size(ui.available_size(), egui::Sense::hover());
        let mut at = contained(natural, frame);
        // En haut, comme un message : une petite image au milieu d'un grand vide se cherche.
        at = at.translate(egui::vec2(0.0, frame.top() - at.top()));
        paint(ui, at);
        let response = ui.interact(at, ui.id().with("image"), egui::Sense::click());
        pictured(ui, at, &response, "Image, cliquer pour l'agrandir");
        response.on_hover_cursor(egui::CursorIcon::ZoomIn).clicked()
    }
}

/// Une image qui se clique : un bord sous la souris, un voile quand on la presse.
fn pictured(ui: &egui::Ui, rect: egui::Rect, response: &egui::Response, name: &str) {
    response
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), name));
    let accent = theme::accent(ui.ctx());
    if response.is_pointer_button_down_on() {
        ui.painter()
            .rect_filled(rect, 0, accent.gamma_multiply(0.2));
    }
    if response.hovered() || response.has_focus() {
        let edge = egui::Stroke::new(1.0, accent);
        ui.painter()
            .rect_stroke(rect, 0, edge, egui::StrokeKind::Inside);
    }
}

/// Le texte d'une pièce : sélectionnable, jamais modifiable, jamais interprété.
fn show_text(ui: &mut egui::Ui, text: &TextPreview) {
    ui.horizontal_wrapped(|ui| {
        // La fin de ligne qui termine un fichier n'en commence pas une autre.
        let count = text.lines - usize::from(text.lines > 1 && text.text.ends_with('\n'));
        let lines = if count > 1 { "lignes" } else { "ligne" };
        ui.weak(format!("{} · {} {lines}", text.encoding.label(), count));
        if let Some(note) = text.note() {
            ui.colored_label(theme::warn(ui.ctx()), note);
        }
    });
    ui.add_space(4.0);
    egui::ScrollArea::vertical()
        .id_salt("texte")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Un `&str` : egui n'y écrit pas, et rien n'est recopié à chaque image.
            let mut shown = text.text.as_str();
            ui.add(
                egui::TextEdit::multiline(&mut shown)
                    .font(egui::FontId::monospace(13.0))
                    .desired_width(f32::INFINITY),
            )
            .named("Texte de la pièce jointe");
        });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use crate::pieces::Saved;
    use std::sync::Arc;

    fn piece(name: &str, bytes: &[u8]) -> Piece {
        Piece {
            bytes: PartBytes(Arc::new(bytes.to_vec())),
            class: pieces::classify(Some(name), bytes),
            text: pieces::text_preview(Some(name), bytes),
            drawing: pieces::is_drawing(Some(name), bytes),
            page: pieces::web_page(Some(name), bytes).map(Box::new),
        }
    }

    fn draw(parts: &mut Parts, ui: &mut egui::Ui) -> Option<String> {
        parts.preview(ui, |links, _| {
            links.iter().map(|it| it.url.clone()).collect()
        })
    }

    fn read(name: &str, bytes: &[u8]) -> Outcome {
        Outcome::Read(Box::new(piece(name, bytes)))
    }

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n....";
    const EXE: &[u8] = b"MZ\x90\x00\x03\x00\x00\x00\x04\x00\x00\x00\xff\xff\x00\x00";

    fn attachment(name: &str, mime: &str, size: u64) -> dto::Attachment {
        dto::Attachment {
            name: Some(name.to_owned()),
            mime: mime.to_owned(),
            size,
            content_id: None,
        }
    }

    fn opened(list: &[(&str, &str, u64)]) -> Parts {
        let attachments: Vec<_> = list
            .iter()
            .map(|(name, mime, size)| attachment(name, mime, *size))
            .collect();
        let mut parts = Parts::default();
        parts.reset(1, &attachments, &[]);
        parts.thumbs_from = None;
        parts
    }

    /// Rouvert pendant qu'une pièce s'enregistre, un message attend la même lecture qu'elle.
    #[test]
    fn one_answer_serves_the_save_left_behind_and_the_piece_on_screen() {
        let list = [attachment("notes.txt", "text/plain", 100)];
        for save_again in [false, true] {
            let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
            parts.save(0);
            parts.reset(1, &list, &[]);
            parts.open(0);
            if save_again {
                parts.save(0);
            }
            parts.take_asks();
            parts.arrived(1, 0, read("notes.txt", b"bonjour"));
            let content = &parts.preview.as_ref().unwrap().content;
            assert!(
                !matches!(content, Content::Reading),
                "l'aperçu tourne sans fin"
            );
            let writes = |it: &&Ask| matches!(it, Ask::Fetch(Order::Save { .. }));
            assert_eq!(parts.take_asks().iter().filter(writes).count(), 1);
            let done = Outcome::Saved(pieces::Saved {
                path: "x".into(),
                marked: true,
            });
            parts.arrived(1, 0, done);
            assert_eq!(parts.saving(), 0, "la fermeture attendrait pour toujours");
        }
    }

    fn fetched(asks: &[Ask]) -> Vec<String> {
        asks.iter()
            .filter_map(|it| match it {
                Ask::Fetch(order) => Some(format!("{order:?}")),
                _ => None,
            })
            .collect()
    }

    fn saves(asks: &[Ask]) -> usize {
        asks.iter()
            .filter(|it| matches!(it, Ask::Fetch(Order::Save { .. })))
            .count()
    }

    /// Une pièce lue, qui est un programme.
    pub(crate) fn a_program(name: &str) -> Outcome {
        read(name, EXE)
    }

    /// Une pièce lue, qui est un texte.
    pub(crate) fn a_text(name: &str) -> Outcome {
        read(name, b"Bonjour.\n")
    }

    impl Parts {
        /// Un message d'une seule pièce.
        pub(crate) fn pretend_opened(&mut self, id: i64, name: &str) {
            self.reset(id, &[attachment(name, "application/pdf", 100)], &[]);
        }
    }

    fn a_picture() -> Decoded {
        Decoded {
            image: Arc::new(egui::ColorImage::filled([4, 3], egui::Color32::RED)),
            original: [400, 300],
        }
    }

    /// Une image se clique : Tab l'atteint, son nom le dit, et un bord le montre.
    #[test]
    fn an_image_under_the_keyboard_is_named_and_framed() {
        for actual_size in [false, true] {
            let ctx = egui::Context::default();
            ctx.enable_accesskit();
            let red = egui::ColorImage::filled([4, 3], egui::Color32::RED);
            let texture = ctx.load_texture("image", red, egui::TextureOptions::default());
            let frame = |events| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 500.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    show_image(ui, &texture, [400, 300], actual_size);
                });
                let accent = theme::accent(&ctx);
                let is_edge = |it: &&egui::epaint::ClippedShape| matches!(&it.shape, egui::Shape::Rect(it) if it.stroke.color == accent && it.stroke.width > 0.0);
                let edges = output.shapes.iter().filter(is_edge).count();
                let update = output.platform_output.accesskit_update.take().unwrap();
                output.drop_without_applying_deltas();
                let focused = update.nodes.iter().find(|it| it.0 == update.focus);
                let name = focused.and_then(|it| it.1.label()).unwrap_or_default();
                (name.to_owned(), edges)
            };
            assert_eq!(frame(Vec::new()), (String::new(), 0));
            frame(vec![crate::settle::tests::key(egui::Key::Tab, true)]);
            let (name, edges) = frame(Vec::new());
            assert!(name.starts_with("Image"), "« {name} »");
            assert_eq!(edges, 1);
        }
    }

    #[test]
    fn a_panel_nobody_touched_asks_for_nothing_but_thumbnails() {
        let mut parts = opened(&[
            ("photo.png", "image/png", 100),
            ("notes.txt", "text/plain", 100),
            ("maj.exe", "application/octet-stream", 100),
        ]);
        egui::__run_test_ui(|ui| {
            for _ in 0..3 {
                parts.panel(ui);
            }
            assert!(parts.take_asks().is_empty());
            parts.pump(ui.ctx());
            parts.pump(ui.ctx());
        });
        assert_eq!(fetched(&parts.take_asks()), ["Order(Preview(1, 0))"]);
    }

    #[test]
    fn thumbnails_are_bounded_and_read_one_at_a_time() {
        let many: Vec<(&str, &str, u64)> = (0..40).map(|_| ("a.png", "image/png", 10)).collect();
        let mut parts = opened(&many);
        egui::__run_test_ui(|ui| {
            for part in 0..40 {
                parts.pump(ui.ctx());
                let asked = fetched(&parts.take_asks());
                assert_eq!(asked.len(), usize::from(part < THUMBS), "pièce {part}");
                parts.arrived(1, part, read("a.png", PNG));
                parts.pump(ui.ctx());
                assert!(fetched(&parts.take_asks()).is_empty(), "deux à la fois");
                let key = Picture {
                    id: 1,
                    part,
                    usage: Use::Thumb,
                };
                parts.decoded(ui.ctx(), key, Ok(a_picture()));
            }
        });
        // Trop lourde, ou pas annoncée comme image : jamais lue d'office.
        for (name, mime, size) in [
            ("a.png", "image/png", THUMB_BYTES + 1),
            ("a.png", "image/png", 0),
            ("a.txt", "text/plain", 10),
            ("a.png.exe", "image/png", 10),
        ] {
            let mut parts = opened(&[(name, mime, size)]);
            egui::__run_test_ui(|ui| parts.pump(ui.ctx()));
            assert!(parts.take_asks().is_empty(), "{name} {size}");
        }
    }

    #[test]
    fn a_click_while_the_thumbnail_is_read_shares_its_answer() {
        let mut parts = opened(&[("photo.png", "image/png", 100)]);
        egui::__run_test_ui(|ui| parts.pump(ui.ctx()));
        parts.open(0);
        parts.save(0);
        assert_eq!(fetched(&parts.take_asks()).len(), 1, "une seule lecture");
        parts.arrived(1, 0, read("photo.png", PNG));
        let asks = parts.take_asks();
        assert_eq!(saves(&asks), 1);
        assert!(asks.iter().any(|it| matches!(it, Ask::Decode { .. })));
        assert!(matches!(
            parts.preview.as_ref().unwrap().content,
            Content::Image { .. }
        ));
    }

    #[test]
    fn an_answer_for_another_message_changes_nothing() {
        let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
        parts.open(0);
        parts.reset(2, &[attachment("notes.txt", "text/plain", 100)], &[]);
        assert!(
            parts
                .take_asks()
                .iter()
                .any(|it| matches!(it, Ask::Cancel { id: 1, part: 0 })),
            "la lecture du message quitté continue"
        );
        parts.open(0);
        parts.arrived(1, 0, read("notes.txt", b"secret du premier"));
        assert!(matches!(
            parts.preview.as_ref().unwrap().content,
            Content::Reading
        ));
        egui::__run_test_ui(|ui| {
            let key = Picture {
                id: 1,
                part: 0,
                usage: Use::Thumb,
            };
            parts.decoded(ui.ctx(), key, Ok(a_picture()));
        });
        assert!(matches!(parts.items[0].thumb, Thumb::None));
        // Le contrôle : la bonne réponse, elle, s'affiche.
        parts.arrived(2, 0, read("notes.txt", b"le second"));
        assert!(matches!(
            &parts.preview.as_ref().unwrap().content,
            Content::Text(text) if text.text.contains("le second")
        ));
        // Et rien n'en reste au message suivant.
        parts.reset(3, &[], &[]);
        assert!(parts.preview.is_none() && parts.items.is_empty());
    }

    #[test]
    fn a_dangerous_piece_is_never_written_without_the_confirmation() {
        // Dangereuse par son nom, puis par ses octets seuls : une « photo » qui est un programme.
        for (name, mime, bytes) in [
            ("maj.exe", "application/octet-stream", &b"factice"[..]),
            ("photo.png", "image/png", EXE),
        ] {
            let mut parts = opened(&[(name, mime, 100)]);
            for _ in 0..3 {
                parts.save(0);
                parts.save_previewed();
                parts.save_all();
            }
            parts.arrived(1, 0, read(name, bytes));
            parts.save(0);
            egui::__run_test_ui(|ui| parts.panel(ui));
            assert_eq!(saves(&parts.take_asks()), 0, "{name} écrite sans accord");
            assert!(
                parts.items[0].asking,
                "{name} : la question n'est pas posée"
            );
            parts.refuse(0);
            assert!(!parts.items[0].asking && parts.items[0].held.is_none());
            assert_eq!(saves(&parts.take_asks()), 0);
            // Le contrôle : confirmée, elle s'enregistre, une fois.
            parts.save(0);
            parts.write(0);
            parts.save(0);
            assert_eq!(saves(&parts.take_asks()), 1, "{name}");
        }
        // Et une pièce ordinaire ne pose pas de question.
        let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
        parts.save(0);
        parts.arrived(1, 0, read("notes.txt", b"bonjour"));
        assert_eq!(saves(&parts.take_asks()), 1);
        assert!(!parts.items[0].asking);
    }

    /// Une photo se montre par sa vignette, le reste dans un cadre ; ce qui porte un avertissement y
    /// reste, même si c'est une image.
    #[test]
    fn a_photo_is_a_tile_and_a_program_keeps_its_warning_in_view() {
        use crate::settle::tests::{Screen, click_through, settled};
        let mut parts = opened(&[
            ("sommet.png", "image/png", 100),
            ("col.png", "image/png", 100),
            ("maj.exe", "application/octet-stream", 100),
        ]);
        let mut screen = Screen::new();
        let texts = settled(&mut screen, |ui| parts.panel(ui));
        let count = |label: &str| texts.iter().filter(|it| it.0 == label).count();
        assert_eq!(
            (count("Voir les 2 images"), count("Tout enregistrer")),
            (1, 1)
        );
        assert_eq!(
            (count("Aperçu"), count("Enregistrer…")),
            (0, 1),
            "{texts:?}"
        );
        assert!(texts.iter().any(|it| it.0.contains("C'est un programme")));
        click_through(&mut screen, &["Voir les 2 images"], |ui| parts.panel(ui));
        assert_eq!(parts.preview.as_ref().unwrap().part, 0);
        // Seule, elle s'enregistre sans passer par l'aperçu.
        let mut parts = opened(&[("sommet.png", "image/png", 100)]);
        click_through(&mut Screen::new(), &["Enregistrer"], |ui| parts.panel(ui));
        assert!(parts.items[0].to_save);
        // Abîmée, elle garde sa ligne : la vignette n'aurait rien à montrer.
        parts.items[0].to_save = false;
        parts.items[0].thumb = Thumb::Broken;
        let texts = settled(&mut Screen::new(), |ui| parts.panel(ui));
        assert!(texts.iter().any(|it| it.0 == "sommet.png"), "{texts:?}");
        assert!(!texts.iter().any(|it| it.0 == "Voir l'image"), "{texts:?}");
        parts.items[0].to_save = true;
        // Et l'image qui est un programme redevient une ligne.
        parts.arrived(1, 0, read("sommet.png", EXE));
        let texts = settled(&mut Screen::new(), |ui| parts.panel(ui));
        let says = |label: &str| texts.iter().any(|it| it.0.contains(label));
        assert!(
            says("Ne pas enregistrer") && !says("Voir l'image"),
            "{texts:?}"
        );
    }

    /// Un double-clic sur « Enregistrer… » ne répond pas à la question qu'il fait poser.
    #[test]
    fn a_double_click_does_not_confirm_a_dangerous_piece() {
        use crate::settle::tests::{Screen, click, place};
        let mut parts = opened(&[("maj.exe", "application/octet-stream", 100)]);
        parts.save(0);
        let mut screen = Screen::new();
        let mut step = |after, events| {
            let texts = screen.frame(after, events, |ui| parts.panel(ui));
            (saves(&parts.take_asks()), texts)
        };
        step(0.0, Vec::new());
        let at = place(&step(0.016, Vec::new()).1, "Enregistrer quand même");
        assert_eq!(step(0.048, click(at)).0, 0);
        assert_eq!(step(0.2, click(at)).0, 0);
        // Le contrôle : le même clic, une fois la question lue.
        step(0.4, Vec::new());
        step(0.016, Vec::new());
        assert_eq!(step(0.016, click(at)).0, 1);
    }

    #[test]
    fn a_program_has_no_preview_and_a_page_shows_its_source() {
        let mut parts = opened(&[
            ("maj.exe", "application/octet-stream", 100),
            ("doc.pdf", "application/pdf", 100),
            ("maquette.html", "text/html", 100),
        ]);
        parts.open(0);
        parts.open(1);
        assert!(!parts.is_previewing());
        parts.open_first();
        parts.arrived(1, 2, read("maquette.html", b"<script>alert(1)</script>"));
        assert!(matches!(
            &parts.preview.as_ref().unwrap().content,
            Content::Page { source, .. } if source.text.contains("<script>")
        ));
        // Une « image » qui est un programme : lue, et refusée.
        let mut parts = opened(&[("photo.png", "image/png", 100)]);
        parts.open(0);
        parts.arrived(1, 0, read("photo.png", EXE));
        assert!(matches!(
            parts.preview.as_ref().unwrap().content,
            Content::Trouble(_)
        ));
        assert!(
            !parts
                .take_asks()
                .iter()
                .any(|it| matches!(it, Ask::Decode { .. }))
        );
    }

    #[test]
    fn a_save_survives_leaving_the_message_and_a_danger_still_stops_it() {
        for (bytes, written) in [(&b"bonjour"[..], 1), (EXE, 0)] {
            let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
            parts.save(0);
            parts.reset(2, &[], &[]);
            let left = parts.take_asks();
            assert!(!left.iter().any(|it| matches!(it, Ask::Cancel { .. })));
            parts.arrived(1, 0, read("notes.txt", bytes));
            let asks = parts.take_asks();
            assert_eq!(saves(&asks), written);
            assert_eq!(
                asks.iter().filter(|it| matches!(it, Ask::Say(..))).count(),
                1 - written
            );
        }
    }

    #[test]
    fn an_old_server_greys_everything_and_says_why() {
        let mut parts = opened(&[
            ("photo.png", "image/png", 100),
            ("notes.txt", "text/plain", 100),
        ]);
        parts.open(1);
        parts.arrived(
            1,
            1,
            Outcome::Failed {
                reason: Reason::Outdated,
                saving: false,
                message: "trop ancien".to_owned(),
            },
        );
        parts.close();
        parts.take_asks();
        parts.open(1);
        parts.save(1);
        parts.save_all();
        egui::__run_test_ui(|ui| {
            parts.pump(ui.ctx());
            parts.panel(ui);
        });
        assert!(parts.take_asks().is_empty() && !parts.is_previewing());
        // Au message suivant aussi : c'est le serveur qui est ancien.
        parts.reset(2, &[attachment("b.png", "image/png", 10)], &[]);
        parts.thumbs_from = None;
        egui::__run_test_ui(|ui| parts.pump(ui.ctx()));
        assert!(parts.take_asks().is_empty());
        // Revenu mis à jour, il se redemande.
        parts.server_is_back();
        parts.save(0);
        assert!(!parts.take_asks().is_empty());
    }

    /// Le défaut du 2026-12-22 : seul le dernier fichier écrit se lisait.
    #[test]
    fn saving_everything_says_how_many_where_and_what_failed() {
        let told = |parts: &mut Parts| -> Vec<(Tone, String)> {
            let asks = parts.take_asks().into_iter();
            asks.filter_map(|it| match it {
                Ask::Say(tone, text) => Some((tone, text)),
                _ => None,
            })
            .collect()
        };
        let folder = std::path::Path::new("Telechargements");
        let done = |name: &str| {
            Outcome::Saved(pieces::Saved {
                path: folder.join(name),
                marked: true,
            })
        };
        let full = || Outcome::Failed {
            reason: Reason::Refused,
            saving: true,
            message: "disque plein".to_owned(),
        };
        let names = ["a.txt", "b.txt", "c.txt"];
        let start = || {
            let mut parts = opened(&names.map(|it| (it, "text/plain", 100)));
            parts.save_all();
            for (part, name) in names.into_iter().enumerate() {
                parts.arrived(1, part, read(name, b"bonjour"));
            }
            parts
        };

        let mut parts = start();
        parts.arrived(1, 0, done("a.txt"));
        parts.arrived(1, 1, done("b.txt"));
        assert!(told(&mut parts).is_empty(), "un bilan avant la fin");
        // Le message est quitté : le bilan vient quand même.
        parts.reset(2, &[], &[]);
        parts.arrived(1, 2, done("c.txt"));
        assert_eq!(
            told(&mut parts),
            [(
                Tone::Done,
                "3 pièces enregistrées dans Telechargements.".to_owned()
            )]
        );

        let mut parts = start();
        parts.arrived(1, 0, full());
        parts.arrived(1, 1, done("b.txt"));
        parts.arrived(1, 2, full());
        let said = told(&mut parts);
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(
            said[0],
            (
                Tone::Failed,
                "1 pièce sur 3 enregistrée dans Telechargements. Échec : a.txt — disque plein ; \
                 c.txt — disque plein."
                    .to_owned()
            )
        );

        // Une pièce dangereuse n'est ni enregistrée ni perdue : elle attend.
        let mut parts = opened(&[
            ("maj.exe", "application/octet-stream", 100),
            ("a.txt", "text/plain", 100),
        ]);
        parts.save_all();
        parts.arrived(1, 1, read("a.txt", b"bonjour"));
        parts.arrived(1, 1, done("a.txt"));
        let said = told(&mut parts);
        assert!(said[0].1.contains("1 pièce sur 2") && said[0].1.contains("confirmation"));

        // Le contrôle : une pièce enregistrée seule se dit toujours par son chemin.
        parts.save(1);
        parts.arrived(1, 1, done("a (2).txt"));
        assert!(told(&mut parts)[0].1.contains("a (2).txt"));
    }

    #[test]
    fn a_giving_up_is_not_a_failure() {
        let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
        parts.open(0);
        parts.close();
        parts.open(0);
        // La réponse du premier renoncement arrive pendant la seconde lecture.
        parts.arrived(
            1,
            0,
            Outcome::Failed {
                reason: Reason::Cancelled,
                saving: false,
                message: String::new(),
            },
        );
        assert!(matches!(
            parts.preview.as_ref().unwrap().content,
            Content::Reading
        ));
        parts.arrived(1, 0, read("notes.txt", b"bonjour"));
        assert!(parts.settled());
    }

    #[test]
    fn the_arrows_walk_through_what_can_be_seen() {
        let mut parts = opened(&[
            ("a.txt", "text/plain", 1),
            ("b.exe", "application/octet-stream", 1),
            ("c.txt", "text/plain", 1),
        ]);
        let at = |parts: &Parts| parts.preview.as_ref().map(|it| it.part);
        parts.step(true);
        assert_eq!(at(&parts), None);
        parts.open_first();
        parts.step(false);
        assert_eq!(at(&parts), Some(0));
        parts.step(true);
        assert_eq!(at(&parts), Some(2));
        parts.step(true);
        assert_eq!(at(&parts), Some(2));
        parts.step(false);
        assert_eq!(at(&parts), Some(0));
    }

    #[test]
    fn a_save_shows_until_it_ends_even_after_leaving_the_message() {
        let failed = || Outcome::Failed {
            reason: Reason::Refused,
            saving: true,
            message: "disque plein".to_owned(),
        };
        let notes = [attachment("notes.txt", "text/plain", 100)];
        let mut parts = opened(&[("notes.txt", "text/plain", 100)]);
        parts.open(0);
        parts.arrived(1, 0, read("notes.txt", b"bonjour"));
        parts.save_previewed();
        assert_eq!(saves(&parts.take_asks()), 1);
        assert!(parts.is_saving(0) && parts.saving() == 1);

        // Un autre message : sa pièce de même rang ne s'enregistre pas, l'autre continue.
        parts.reset(2, &notes, &[]);
        assert!(!parts.is_saving(0) && parts.saving() == 1);
        // De retour, le bouton le dit encore, et un second clic ne demande rien.
        parts.reset(1, &notes, &[]);
        assert!(parts.is_saving(0));
        parts.take_asks();
        parts.save(0);
        assert!(parts.take_asks().is_empty());

        // Son échec se dit même d'ailleurs.
        parts.reset(2, &notes, &[]);
        parts.take_asks();
        parts.arrived(1, 0, failed());
        assert_eq!(parts.saving(), 0);
        assert!(matches!(
            parts.take_asks().as_slice(),
            [Ask::Say(Tone::Failed, text)] if text.contains("disque plein")
        ));
    }

    #[test]
    fn what_was_written_is_said_wherever_we_are() {
        let mut parts = opened(&[]);
        let saved = Saved {
            path: "Téléchargements/notes (2).txt".into(),
            marked: true,
        };
        parts.arrived(99, 0, Outcome::Saved(saved));
        assert!(matches!(
            parts.take_asks().as_slice(),
            [Ask::Say(Tone::Done, text)] if text.contains("notes (2).txt")
        ));
    }

    #[test]
    fn a_name_that_hid_characters_is_reported_and_an_honest_one_is_not() {
        let parts = opened(&[
            ("facture\u{202e}fdp.exe", "application/pdf", 10),
            ("facture\u{200b}.pdf", "application/pdf", 10),
            ("été 田中.pdf", "application/pdf", 10),
        ]);
        let told: Vec<bool> = parts.items.iter().map(|it| it.disguised).collect();
        assert_eq!(told, [true, true, false]);
        assert_eq!(parts.items[0].name, "facturefdp.exe");
    }

    #[test]
    fn an_elided_name_keeps_its_extension() {
        let long = format!("rapport-{}.pdf.exe", "tres-long-".repeat(20));
        for room in [12, 20, 60] {
            let shown = elided(&long, |it| it.chars().count() <= room);
            assert!(shown.ends_with(".exe"), "{shown}");
            assert!(shown.contains('…'));
            assert!(shown.chars().count() <= room, "{shown}");
        }
        assert_eq!(elided("court.txt", |_| true), "court.txt");
        // Même quand rien ne tient, l'extension reste et rien ne panique.
        assert!(elided(&long, |_| false).ends_with(".exe"));
        assert_eq!(elided("é", |_| false).chars().count(), 2);
    }

    const PAGE: &[u8] = b"<html><body><h1>Maquette</h1><script>alert('jamais')</script>\
        <img src=\"https://loin.example/p.png\"><img src=\"cid:photo@exemple\">\
        <a href=\"https://a.example/\">ici</a></body></html>";

    /// Une page de 100 points de large, haute de `height`, avec un lien en haut.
    fn a_sheet(height: u32) -> Laid {
        Laid {
            width: 100,
            height,
            density: 1.0,
            tiles: vec![crate::studio::Tile {
                x: 0,
                y: 0,
                image: Arc::new(egui::ColorImage::filled([100, 100], egui::Color32::RED)),
            }],
            links: vec![Link {
                url: "https://a.example/".to_owned(),
                rects: vec![mailview::Rect {
                    x: 0,
                    y: 0,
                    width: 100,
                    height: 50,
                }],
            }],
            truncated: false,
        }
    }

    fn page_jobs(parts: &mut Parts) -> Vec<PageJob> {
        let asks = parts.take_asks().into_iter();
        asks.filter_map(|it| match it {
            Ask::LayOut(job) => Some(job),
            _ => None,
        })
        .collect()
    }

    /// Ouvre la pièce, donne ses octets, dessine, et rend sa demande de mise en page.
    fn ask_for(parts: &mut Parts, ui: &mut egui::Ui, part: usize, bytes: &[u8]) -> PageJob {
        parts.open(part);
        let name = parts.items[part].name.clone();
        parts.arrived(1, part, read(&name, bytes));
        draw(parts, ui);
        draw(parts, ui);
        let mut jobs = page_jobs(parts);
        assert_eq!(
            jobs.len(),
            1,
            "une demande, quel que soit le nombre d'images"
        );
        jobs.swap_remove(0)
    }

    const TWO_PAGES: &[(&str, &str, u64)] = &[
        ("un.html", "text/html", 100),
        ("deux.html", "text/html", 100),
        ("trois.svg", "image/svg+xml", 100),
    ];

    #[test]
    fn a_piece_without_a_preview_says_what_it_is() {
        const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
        for (name, mime, label) in [
            ("budget.xlsx", XLSX, "Tableur"),
            ("BUDGET.XLS", "application/octet-stream", "Tableur"),
            ("budget.ods", "", "Tableur"),
            ("lettre.docx", "", "Document"),
            ("photos.zip", "application/zip", "Archive"),
            ("budget", XLSX, "Tableur"),
            // Le contrôle : l'inconnu, et ce qui se dit autrement.
            ("budget.dat", XLSX, "Fichier"),
            ("budget.csv", "text/csv", "Texte"),
            ("budget.xlsx.exe", XLSX, "Fichier"),
            ("budget.xlsm", XLSX, "Fichier"),
        ] {
            let parts = opened(&[(name, mime, 100)]);
            assert_eq!(parts.items[0].label(), label, "{name}");
        }
        // Les octets, une fois lus, ne sont qu'un paquet ZIP : ça reste un classeur.
        let mut parts = opened(&[("budget.xlsx", XLSX, 100)]);
        parts.items[0].class = Some(pieces::classify(
            Some("budget.xlsx"),
            b"PK\x03\x04\x14\0\0\0",
        ));
        assert_eq!(parts.items[0].label(), "Tableur");
        // Et un programme qui s'en donne le nom n'en est pas un.
        parts.items[0].class = Some(pieces::classify(Some("budget.xlsx"), b"MZ\x90\0\x03\0\0\0"));
        assert_eq!(parts.items[0].label(), "Fichier");
    }

    #[test]
    fn a_web_page_opens_laid_out_and_gets_nothing_of_the_message() {
        let mut parts = opened(TWO_PAGES);
        egui::__run_test_ui(|ui| {
            let job = ask_for(&mut parts, ui, 0, PAGE);
            assert_eq!(job.sheet, Sheet::Piece);
            assert!(job.parts.is_empty(), "une image du message");
            assert!(job.html.contains("<h1>Maquette</h1>"));
            for gone in ["script", "loin.example", "cid:"] {
                assert!(!job.html.contains(gone), "{gone}");
            }
            assert!(!parts.settled());
            parts.laid(job.ticket, Ok(a_sheet(100)));
            assert!(parts.settled() && parts.page.0.is_shown());
            assert_eq!(parts.items[0].label(), "Page web");
            // La source, puis la page, sans la redemander.
            parts.switch_page();
            assert!(!parts.page.0.is_shown());
            draw(&mut parts, ui);
            parts.switch_page();
            draw(&mut parts, ui);
            assert!(parts.page.0.is_shown() && page_jobs(&mut parts).is_empty());
            // Un SVG se décode comme une image, et sa source reste s'il ne se dessine pas.
            parts.open(2);
            parts.arrived(1, 2, read("trois.svg", b"<svg><text>a</text></svg>"));
            draw(&mut parts, ui);
            let asks = parts.take_asks();
            assert!(!asks.iter().any(|it| matches!(it, Ask::LayOut(_))));
            assert!(asks.iter().any(|it| matches!(it, Ask::Decode { .. })));
            assert_eq!(parts.items[2].label(), "Image");
            let key = Picture {
                id: 1,
                part: 2,
                usage: Use::Fit,
            };
            parts.decoded(ui.ctx(), key, Err(mailview::Failure::Corrupt));
            draw(&mut parts, ui);
            let preview = parts.preview.as_ref().unwrap();
            assert!(matches!(preview.content, Content::Trouble(_)) && preview.source.is_some());
        });
    }

    #[test]
    fn the_page_of_another_piece_is_never_shown() {
        let mut parts = opened(TWO_PAGES);
        egui::__run_test_ui(|ui| {
            let first = ask_for(&mut parts, ui, 0, PAGE);
            parts.page.0.mode = Mode::Text;
            parts.step(true);
            let asks = parts.take_asks();
            assert!(asks.iter().any(|it| matches!(it, Ask::ForgetPage)));
            // Avant même que la suivante soit lue.
            parts.laid(first.ticket, Ok(a_sheet(100)));
            assert!(!parts.page.0.is_shown());
            let second = ask_for(&mut parts, ui, 1, PAGE);
            parts.laid(first.ticket, Ok(a_sheet(100)));
            assert!(!parts.page.0.is_shown(), "la page de la pièce précédente");
            // Le contrôle : la sienne s'affiche.
            parts.laid(second.ticket, Ok(a_sheet(100)));
            assert!(parts.page.0.is_shown());
            // Rien n'en reste en revenant, ni au message suivant.
            parts.step(false);
            assert!(!parts.page.0.is_shown());
            let again = ask_for(&mut parts, ui, 0, PAGE);
            parts.reset(2, &[attachment("un.html", "text/html", 100)], &[]);
            parts.open(0);
            parts.laid(again.ticket, Ok(a_sheet(100)));
            assert!(!parts.page.0.is_shown());
        });
    }

    #[test]
    fn a_page_that_does_not_come_leaves_its_source_and_says_why() {
        use crate::settle::tests::Screen;
        let mut parts = opened(TWO_PAGES);
        let mut screen = Screen::new();
        let mut shown = |parts: &mut Parts| -> Vec<String> {
            let drawn = screen.frame(0.016, Vec::new(), |ui| _ = draw(parts, ui));
            drawn.into_iter().map(|it| it.0).collect()
        };
        parts.open(0);
        parts.arrived(1, 0, read("un.html", PAGE));
        let says = |texts: &[String], what: &str| texts.iter().any(|it| it.contains(what));
        let texts = shown(&mut parts);
        assert!(says(&texts, "Mise en page…") && !says(&texts, "alert('jamais')"));
        let job = page_jobs(&mut parts).swap_remove(0);
        parts.laid(job.ticket, Err(mailview::Failure::Timeout));
        let texts = shown(&mut parts);
        assert!(says(&texts, "source affichée") && says(&texts, "trop de temps"));
        assert!(says(&texts, "alert('jamais')") && parts.settled());
        // Une page qui n'est faite que de scripts.
        parts.step(true);
        parts.arrived(
            1,
            1,
            read("deux.html", b"<html><script>alert(2)</script></html>"),
        );
        let texts = shown(&mut parts);
        assert!(says(&texts, "vide sans ses scripts") && says(&texts, "alert(2)"));
        assert!(page_jobs(&mut parts).is_empty() && parts.settled());
    }

    /// L'avertissement est hors de la page : la faire défiler ne le déplace pas.
    #[test]
    fn the_warning_stays_above_the_page_and_a_link_only_asks() {
        use crate::settle::tests::{Screen, click};
        let mut parts = opened(TWO_PAGES);
        let mut screen = Screen::new();
        let mut link = None;
        let mut frame = |parts: &mut Parts, events: Vec<egui::Event>| {
            screen.frame(0.1, events, |ui| link = draw(parts, ui).or(link.take()))
        };
        parts.open(0);
        parts.arrived(1, 0, read("un.html", PAGE));
        frame(&mut parts, Vec::new());
        let job = page_jobs(&mut parts).swap_remove(0);
        parts.laid(job.ticket, Ok(a_sheet(5_000)));
        frame(&mut parts, Vec::new());
        let warning = |texts: &[(String, egui::Pos2)]| {
            let found = texts.iter().find(|it| it.0.contains("écran de connexion"));
            found.unwrap_or_else(|| panic!("pas d'avertissement")).1
        };
        let before = warning(&frame(&mut parts, Vec::new()));
        let inside = egui::pos2(40.0, before.y + 60.0);
        frame(&mut parts, click(inside));
        frame(&mut parts, Vec::new());
        let wheel = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -900.0),
            phase: egui::TouchPhase::Move,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut parts, vec![egui::Event::PointerMoved(inside), wheel]);
        for _ in 0..10 {
            frame(&mut parts, Vec::new());
        }
        let after = warning(&frame(&mut parts, Vec::new()));
        assert_eq!(before, after);
        // Le contrôle : la page, elle, a défilé — le lien n'est plus sous le pointeur.
        assert_eq!(link.take().as_deref(), Some("https://a.example/"));
        screen.frame(0.1, click(inside), |ui| {
            link = draw(&mut parts, ui).or(link.take())
        });
        screen.frame(0.1, Vec::new(), |ui| {
            link = draw(&mut parts, ui).or(link.take())
        });
        assert_eq!(link, None);
        // Et rien ne s'est ouvert : le lien est rendu, pas suivi.
        assert!(parts.is_previewing());
    }

    impl Parts {
        /// Une page web en aperçu, lue.
        pub(crate) fn pretend_page(&mut self, id: i64, html: &str) {
            self.reset(id, &[attachment("page.html", "text/html", 100)], &[]);
            self.open(0);
            self.arrived(id, 0, read("page.html", html.as_bytes()));
        }

        pub(crate) fn page_mode(&self) -> Mode {
            self.page.0.mode
        }
    }

    #[test]
    fn every_state_draws() {
        let list = [
            ("photo.png", "image/png", 100),
            ("notes.txt", "text/plain", 100),
            ("maj.exe", "application/octet-stream", 100),
            ("doc.pdf", "application/pdf", 100),
        ];
        egui::__run_test_ui(|ui| {
            let mut parts = opened(&list);
            parts.pump(ui.ctx());
            parts.panel(ui);
            parts.arrived(1, 0, read("photo.png", PNG));
            let key = |usage| Picture {
                id: 1,
                part: 0,
                usage,
            };
            parts.decoded(ui.ctx(), key(Use::Thumb), Ok(a_picture()));
            parts.save(2);
            parts.panel(ui);
            parts.open(0);
            draw(&mut parts, ui);
            parts.arrived(1, 0, read("photo.png", PNG));
            parts.take_asks();
            draw(&mut parts, ui);
            // Une demande de décodage, une seule, quel que soit le nombre d'images dessinées.
            draw(&mut parts, ui);
            let asks = parts.take_asks();
            assert_eq!(asks.len(), 1);
            parts.decoded(ui.ctx(), key(Use::Fit), Ok(a_picture()));
            draw(&mut parts, ui);
            assert!(parts.settled());
            parts.preview.as_mut().unwrap().actual_size = true;
            draw(&mut parts, ui);
            parts.decoded(ui.ctx(), key(Use::Full), Err(mailview::Failure::Corrupt));
            draw(&mut parts, ui);
            parts.step(true);
            parts.arrived(1, 1, read("notes.txt", b"bonjour"));
            draw(&mut parts, ui);
            assert!(parts.is_previewing());
        });
    }

    #[test]
    fn every_gesture_of_the_pieces_answers_the_mouse() {
        let list = [
            ("photo.png", "image/png", 100),
            ("notes.txt", "text/plain", 100),
            ("outil.exe", "application/octet-stream", 100),
        ];
        crate::feedback::check("pièces", &[], || {
            let mut parts = opened(&list);
            move |ui: &mut egui::Ui| parts.panel(ui)
        });
        crate::feedback::check("pièce dangereuse", &[], || {
            let mut parts = opened(&list);
            parts.save(2);
            parts.arrived(1, 2, read("outil.exe", EXE));
            move |ui: &mut egui::Ui| parts.panel(ui)
        });
        crate::feedback::check("aperçu d'une page", &[], || {
            let mut parts = Parts::default();
            parts.pretend_page(1, "<p>Bonjour</p>");
            move |ui: &mut egui::Ui| {
                draw(&mut parts, ui);
            }
        });
        crate::feedback::check("aperçu d'une image", &[], || {
            let mut parts = opened(&list);
            parts.open(0);
            parts.arrived(1, 0, read("photo.png", PNG));
            let mut decoded = false;
            move |ui: &mut egui::Ui| {
                draw(&mut parts, ui);
                if !decoded {
                    decoded = true;
                    let key = Picture {
                        id: 1,
                        part: 0,
                        usage: Use::Fit,
                    };
                    parts.decoded(ui.ctx(), key, Ok(a_picture()));
                }
            }
        });
        crate::feedback::check("aperçu", &[], || {
            let mut parts = opened(&list);
            parts.open(1);
            move |ui: &mut egui::Ui| {
                draw(&mut parts, ui);
            }
        });
    }
}
