//! Le rendu : du HTML hostile à des bandes de pixels. **Tourne dans l'enfant.**
//!
//! L'ordre est la garantie. Une seule chose précède l'assainisseur — [`stand_in_for_parts`], qui
//! ne fait que nommer autrement des images, et dont la sortie est assainie comme le reste. Après
//! lui, plus aucune retouche du texte : les accommodements se font sur l'arbre déjà analysé, où
//! une valeur d'attribut ne peut pas devenir une balise.
//!
//! Public seulement pour l'exemple de mesure et les tests : l'appelant passe par
//! [`crate::Viewer`].

use std::collections::HashSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use base64::Engine as _;
use blitz_dom::{
    Attribute, BULLET_FONT, BaseDocument, DocumentConfig, ElementData, FontContext, NodeId, Point,
    QualName, StyleThreading, UserAgentStylesheet, local_name, ns,
};
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request, Url};
use blitz_traits::shell::{ColorScheme, Viewport};

use crate::wire::{LINKS_CAP, RECTS_CAP, URLS_CAP, acceptable_url, canvas_width};
use crate::{Failure, MAX_PIXELS, MAX_WIDTH, Rect, picture};

/// L'imbrication la plus profonde rendue. Le moteur descend l'arbre par récursion : c'est ce
/// plafond, avec la pile de l'enfant, qui l'empêche de déborder.
const DEPTH_CAP: usize = 1_000;
/// Le nombre de nœuds d'un message.
const NODES_CAP: usize = 200_000;
/// Les pixels d'une image embarquée, et de toutes ensemble : elles restent décodées en entier
/// pendant le rendu, à quatre octets chacun.
const INLINE_PIXELS_CAP: u64 = 50_000_000;
const INLINE_TOTAL_CAP: u64 = 64_000_000;

/// Le type inventé qui désigne une partie fournie par l'appelant. Un message peut l'écrire
/// lui-même : il n'y gagne que d'afficher l'une de **ses** images.
const PART_TYPE: &str = "image/x-mailview-part";

/// Le fond est blanc — un mail est écrit pour du blanc —, et une image absente garde sa place et se
/// voit, sans rien demander à personne.
const HOUSE_CSS: &str =
    "html { background-color: #fff; font-family: 'Segoe UI', system-ui, sans-serif; }
img:not([src]) { background-color: #eceef1; }";

/// Combien de fois élargir les tableaux à leur contenu : un par niveau d'imbrication d'un bouton.
const WIDENINGS: usize = 3;

/// Que faire de la `height` d'une cellule de tableau, que le moteur prend pour une hauteur exacte
/// là où CSS 2.1 §17.5.3 en fait un minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cells {
    /// Ne rien faire : le défaut du moteur, pour mesurer.
    Keep,
    /// La retirer.
    Drop,
    /// En faire une `min-height`.
    Minimum,
}

/// Ce que le moteur de rendu garde d'un message à l'autre : les polices du système, énumérées une
/// fois.
pub struct Engine {
    fonts: FontContext,
    cells: Cells,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine").finish_non_exhaustive()
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new(Cells::Minimum)
    }
}

impl Engine {
    /// Énumère les polices.
    #[must_use]
    pub fn new(cells: Cells) -> Self {
        let mut fonts = FontContext::new();
        fonts
            .collection
            .register_fonts(BULLET_FONT.to_vec().into(), None);
        Self { fonts, cells }
    }

    /// Assainit puis met en page. `parts` : les identifiants et les octets des images fournies.
    ///
    /// # Errors
    ///
    /// Un message trop profond ou trop long.
    pub fn lay_out(
        &self,
        html: &str,
        parts: Vec<(String, Vec<u8>)>,
        width: u32,
        scale: f32,
    ) -> Result<Page, Failure> {
        let named = stand_in_for_parts(html, &parts);
        let cleaned = mailhtml::clean(&named, mailhtml::Policy::default());
        drop(named);
        let remote = u32::try_from(cleaned.blocked_images).unwrap_or(u32::MAX);
        self.lay_out_unsanitised(&cleaned.html, parts, width, scale, remote)
    }

    /// La suite, sur du HTML **déjà assaini**. Séparée pour une seule raison : le test qui prouve
    /// que la deuxième barrière tient quand la première manque. Privée : hors de ce module, aucun
    /// chemin n'évite l'assainisseur.
    fn lay_out_unsanitised(
        &self,
        html: &str,
        parts: Vec<(String, Vec<u8>)>,
        width: u32,
        scale: f32,
        images_remote: u32,
    ) -> Result<Page, Failure> {
        let scale = if scale.is_finite() {
            scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let asked = canvas_width(width, scale);
        let refused = Arc::new(AtomicU32::new(0));
        let provider = Arc::new(OnlyWhatWasGiven {
            parts: parts.into_iter().map(|(_, bytes)| bytes.into()).collect(),
            budget: Mutex::new(INLINE_TOTAL_CAP),
            refused: Arc::clone(&refused),
        });
        let config = DocumentConfig {
            viewport: Some(Viewport::new(asked, 800, scale, ColorScheme::Light)),
            net_provider: Some(provider),
            font_ctx: Some(self.fonts.clone()),
            ua_stylesheets: vec![
                UserAgentStylesheet::default_sheet(),
                UserAgentStylesheet::parse(HOUSE_CSS),
            ],
            // Une reprise refait tout : en mode incrémental, un élément rétréci garderait le
            // débordement de la mise en page d'avant, et la page une marge vide à droite.
            incremental: Some(false),
            // L'enfant n'a plus le droit de créer un fil quand il met en page.
            style_threading: StyleThreading::Sequential,
            ..DocumentConfig::default()
        };
        let mut doc = HtmlDocument::from_html(html, config);
        check_shape(&doc)?;
        // Les images sont servies pendant l'analyse ; ceci les range dans l'arbre.
        doc.handle_messages();
        let (images_missing, captions) = set_aside_missing_images(&mut doc);
        settle_background_colors(&mut doc);
        color_fonts(&mut doc);
        mend_tables(&mut doc);
        separate_borders(&mut doc);
        free_spanned_columns(&mut doc);
        describe_columns(&mut doc);
        settle_boxes(&mut doc);
        relax_cell_heights(&mut doc, self.cells);
        doc.resolve(0.0);
        // Les deux reprises ne coûtent une seconde mise en page qu'aux messages qui en ont besoin.
        if canvas(&doc, asked, scale).0 > asked && compress(&mut doc, &captions) {
            doc.resolve(0.0);
        }
        for _ in 0..WIDENINGS {
            if !widen_tables(&mut doc) {
                break;
            }
            doc.resolve(0.0);
        }

        let (width, height, truncated) = canvas(&doc, asked, scale);
        let links = links(&doc, &captions, scale, width, height);
        Ok(Page {
            doc,
            scale,
            width,
            height,
            truncated,
            links,
            images_missing,
            images_remote,
            refused: refused.load(Ordering::Relaxed),
        })
    }
}

/// Un message mis en page, prêt à peindre.
pub struct Page {
    doc: HtmlDocument,
    scale: f32,
    /// La largeur de l'image.
    pub width: u32,
    /// Sa hauteur.
    pub height: u32,
    /// Vrai si le bas est coupé.
    pub truncated: bool,
    /// Les cibles et leurs rectangles.
    pub links: Vec<(String, Vec<Rect>)>,
    /// Les images qui ne se montrent pas.
    pub images_missing: u32,
    /// Celles qui viendraient d'un serveur.
    pub images_remote: u32,
    /// Les demandes refusées par le fournisseur de ressources.
    pub refused: u32,
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page").finish_non_exhaustive()
    }
}

impl Page {
    /// L'arbre mis en page. Pour `examples/mesurer.rs`, qui relève la place des mots et des blocs ;
    /// l'application ne s'en sert pas. À lire **avant** [`Page::paint`], qui fait défiler.
    #[must_use]
    pub fn document(&self) -> &BaseDocument {
        &self.doc
    }

    /// Peint les lignes `y..y + height` sur fond blanc, bande par bande de `band` lignes au plus,
    /// et les remet dans l'ordre à `emit`.
    ///
    /// # Errors
    ///
    /// Celles de `emit`.
    pub fn paint<E>(
        &mut self,
        band: u32,
        mut emit: impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let (width, scale) = (self.width, f64::from(self.scale));
        let mut buffer = Vec::new();
        let mut y = 0;
        while y < self.height {
            let tall = (self.height - y).min(band);
            // Un peintre par bande, et le document défilé jusqu'à elle : le moteur ne peint que
            // ce qui tombe dans la fenêtre. Le défilement s'arrête sur un pixel CSS **entier**,
            // quelques lignes plus haut s'il le faut : sinon l'arrondi des positions ne serait pas
            // le même d'une bande à l'autre, et un caractère à cheval se couperait.
            let extra = whole_scroll(y, scale);
            self.doc.set_viewport_scroll(Point {
                x: 0.0,
                y: f64::from(y - extra) / scale,
            });
            let mut renderer = VelloCpuImageRenderer::new(width, tall + extra);
            let doc = &mut self.doc;
            renderer.render_to_vec(
                |scene| blitz_paint::paint_scene(scene, doc, scale, width, tall + extra, 0, 0),
                &mut buffer,
            );
            let skipped = extra as usize * width as usize * 4;
            emit(tall, buffer.get(skipped..).unwrap_or_default())?;
            y += tall;
        }
        Ok(())
    }
}

/// De combien de lignes remonter depuis `y` pour tomber sur un pixel CSS entier : le plus loin
/// possible dans les 128 lignes du dessus, pour que ce qui chevauche la couture garde une position
/// positive — l'arrondi d'une demie change de sens sous zéro. Zéro si aucune n'y tombe.
fn whole_scroll(y: u32, scale: f64) -> u32 {
    (0..=y.min(128))
        .rev()
        .find(|extra| (f64::from(y - extra) / scale).fract() == 0.0)
        .unwrap_or(0)
}

/// Remplace chaque `src="cid:X"` par une image `data:` factice qui porte le numéro de la partie.
///
/// L'assainisseur retire tout `cid:`, et il a raison : cette substitution se fait donc **avant**
/// lui, et ce qu'elle produit passe par lui. Elle n'a pas à être exacte — se tromper, c'est au
/// pire montrer une image du message à la place d'une autre.
fn stand_in_for_parts(html: &str, parts: &[(String, Vec<u8>)]) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut copied = 0;
    let mut at = 0;
    while let Some(found) = find_ignoring_case(bytes, at, b"cid:") {
        at = found + 4;
        if !follows_src(bytes, found) {
            continue;
        }
        let end = bytes[at..]
            .iter()
            .position(|b| matches!(b, b'"' | b'\'' | b'>' | b'<') || b.is_ascii_whitespace())
            .map_or(bytes.len(), |len| at + len);
        // Les deux bornes suivent ou précèdent un octet ASCII : ce sont des limites de caractère.
        let wanted = plain_id(&html[at..end]);
        let index = parts.iter().position(|(cid, _)| plain_id(cid) == wanted);
        out.push_str(&html[copied..found]);
        out.push_str("data:");
        out.push_str(PART_TYPE);
        out.push(';');
        out.push_str(&index.map_or_else(|| "absent".to_owned(), |it| it.to_string()));
        out.push(',');
        copied = end;
        at = end;
    }
    out.push_str(&html[copied..]);
    out
}

fn find_ignoring_case(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    bytes
        .get(from..)?
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|offset| from + offset)
}

/// Vrai si ce qui précède `at` est `src=`, guillemet et blancs compris.
fn follows_src(bytes: &[u8], at: usize) -> bool {
    let before = bytes[..at].trim_ascii_end();
    let before = before
        .strip_suffix(b"\"")
        .or_else(|| before.strip_suffix(b"'"))
        .unwrap_or(before)
        .trim_ascii_end();
    before.strip_suffix(b"=").is_some_and(|it| {
        let it = it.trim_ascii_end();
        it.len() >= 3 && it[it.len() - 3..].eq_ignore_ascii_case(b"src")
    })
}

/// Un `Content-ID` sans ses chevrons ni son codage d'URL.
fn plain_id(raw: &str) -> Vec<u8> {
    percent_decoded(
        raw.trim()
            .trim_start_matches('<')
            .trim_end_matches('>')
            .as_bytes(),
    )
}

fn percent_decoded(raw: &[u8]) -> Vec<u8> {
    let hex = |b: Option<&u8>| b.and_then(|&b| char::from(b).to_digit(16));
    let mut out = Vec::with_capacity(raw.len());
    let mut at = 0;
    while let Some(&byte) = raw.get(at) {
        if byte == b'%'
            && let (Some(high), Some(low)) = (hex(raw.get(at + 1)), hex(raw.get(at + 2)))
            && let Ok(value) = u8::try_from(high * 16 + low)
        {
            out.push(value);
            at += 3;
        } else {
            out.push(byte);
            at += 1;
        }
    }
    out
}

/// Le fournisseur de ressources du moteur : deux sortes d'images, et un refus pour le reste.
///
/// Il ne sait pas ouvrir de connexion. Un refus est **répondu** — [`NetHandler::error`] —, sinon
/// le moteur attendrait une feuille de style qui ne viendra pas et ne peindrait rien.
struct OnlyWhatWasGiven {
    parts: Vec<Bytes>,
    /// Les pixels encore permis, toutes images confondues.
    budget: Mutex<u64>,
    refused: Arc<AtomicU32>,
}

impl OnlyWhatWasGiven {
    /// Les octets d'une image vérifiée, ou rien.
    fn serve(&self, url: &Url) -> Option<Bytes> {
        if url.scheme() != "data" {
            return None;
        }
        let (kind, payload) = url.path().split_once(',')?;
        let bytes = if let Some(index) = kind
            .strip_prefix(PART_TYPE)
            .and_then(|it| it.strip_prefix(';'))
        {
            self.parts.get(index.parse::<usize>().ok()?)?.clone()
        } else {
            let base = kind.trim_end().to_ascii_lowercase();
            if !base.starts_with("image/") || !base.ends_with("base64") {
                return None;
            }
            let mut raw = percent_decoded(payload.as_bytes());
            raw.retain(|b| !b.is_ascii_whitespace() && *b != b'=');
            Bytes::from(
                base64::engine::general_purpose::STANDARD_NO_PAD
                    .decode(raw)
                    .ok()?,
            )
        };
        self.verified(bytes)
    }

    /// **Les dimensions avant les pixels** : le moteur décode sans plafond de dimensions.
    fn verified(&self, bytes: Bytes) -> Option<Bytes> {
        let probe = picture::probe(&bytes, INLINE_PIXELS_CAP).ok()?;
        {
            let mut budget = self.budget.lock().ok()?;
            *budget = budget.checked_sub(probe.pixels)?;
        }
        if probe.orientation == image::metadata::Orientation::NoTransforms {
            return Some(bytes);
        }
        // Le moteur ignore l'orientation : une photo de téléphone sortirait couchée.
        let (_, upright) = picture::decode(&bytes, INLINE_PIXELS_CAP).ok()?;
        let mut out = std::io::Cursor::new(Vec::new());
        upright.write_to(&mut out, image::ImageFormat::Bmp).ok()?;
        Some(Bytes::from(out.into_inner()))
    }
}

impl NetProvider for OnlyWhatWasGiven {
    fn fetch(&self, _doc: usize, request: Request, handler: Box<dyn NetHandler>) {
        let served = self.serve(&request.url);
        let url = String::from(request.url);
        if let Some(bytes) = served {
            handler.bytes(url, bytes);
        } else {
            self.refused.fetch_add(1, Ordering::Relaxed);
            handler.error(url, String::new());
        }
    }
}

/// Refuse un arbre trop profond ou trop grand, **avant** toute descente récursive. Le parcours est
/// donc itératif.
fn check_shape(doc: &BaseDocument) -> Result<(), Failure> {
    if doc.tree().len() > NODES_CAP {
        return Err(Failure::TooComplex);
    }
    let mut stack = vec![(doc.root_node().id, 0_usize)];
    while let Some((id, depth)) = stack.pop() {
        if depth > DEPTH_CAP {
            return Err(Failure::TooComplex);
        }
        if let Some(node) = doc.get_node(id) {
            stack.extend(node.children.iter().map(|&child| (child, depth + 1)));
        }
    }
    Ok(())
}

/// Les nœuds de ce nom, dans l'ordre du document.
fn elements(doc: &BaseDocument, wanted: impl Fn(&str) -> bool) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack = vec![doc.root_node().id];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if node
            .element_data()
            .is_some_and(|element| wanted(&element.name.local))
        {
            found.push(id);
        }
        stack.extend(node.children.iter().rev());
    }
    found
}

fn attribute(name: blitz_dom::LocalName) -> QualName {
    QualName::new(None, ns!(), name)
}

/// Donne à chaque image qui n'a pas de pixels un emplacement neutre, avec son texte de remplacement
/// quand il y a la place de le lire, et les compte.
///
/// Le texte compte : beaucoup d'infolettres écrivent leurs boutons et leurs titres dans des images,
/// et les images distantes ne se chargent pas.
fn set_aside_missing_images(doc: &mut BaseDocument) -> (u32, HashSet<NodeId>) {
    let missing: Vec<(NodeId, Option<Caption>)> = elements(doc, |name| name == "img")
        .into_iter()
        .filter_map(|id| {
            let element = doc.get_node(id)?.element_data()?;
            element
                .raster_image_data()
                .is_none()
                .then(|| (id, Caption::of(element)))
        })
        .collect();
    let mut captions = HashSet::new();
    let mut mutator = doc.mutate();
    for (id, caption) in &missing {
        mutator.clear_attribute(*id, attribute(local_name!("src")));
        if let Some(caption) = caption {
            let style = Attribute {
                name: attribute(local_name!("style")),
                value: caption.style.as_str().into(),
            };
            let boxed = mutator.create_element(
                QualName::new(None, ns!(html), local_name!("span")),
                vec![style],
            );
            let text = mutator.create_text_node(&caption.text);
            mutator.append_children(boxed, &[text]);
            for (name, value) in CAPTION_STYLE {
                mutator.set_style_property(boxed, name, value);
            }
            if !caption.placed {
                mutator.set_style_property(boxed, "display", "inline-block");
            }
            mutator.replace_node_with(*id, &[boxed]);
            captions.insert(boxed);
        }
    }
    drop(mutator);
    let count = u32::try_from(missing.len()).unwrap_or(u32::MAX);
    (count, captions)
}

/// Le texte de remplacement le plus long montré.
const CAPTION_CAP: usize = 200;

/// L'habillage d'un texte de remplacement. Sombre sur gris clair, quelle que soit la couleur
/// héritée : un texte blanc hérité d'un bouton serait illisible.
const CAPTION_STYLE: &[(&str, &str)] = &[
    ("background-color", "#eceef1"),
    ("color", "#5f6368"),
    ("font-family", "sans-serif"),
    ("font-size", "12px"),
    ("font-weight", "normal"),
    ("line-height", "16px"),
    ("text-decoration", "none"),
    ("box-sizing", "border-box"),
    ("padding", "2px 4px"),
    ("overflow", "hidden"),
    ("max-width", "100%"),
];

/// Le texte de remplacement d'une image, et la place qu'elle demandait.
struct Caption {
    text: String,
    /// Le style de l'image, repris pour ses marges et sa façon de se placer, dimensions comprises.
    style: String,
    /// Le style dit déjà comment se placer — `block`, `none`.
    placed: bool,
}

impl Caption {
    fn of(element: &ElementData) -> Option<Self> {
        let text: String = element
            .attr(local_name!("alt"))?
            .trim()
            .chars()
            .take(CAPTION_CAP)
            .collect();
        let style = element.attr(local_name!("style")).unwrap_or_default();
        let pixels = |name, raw: Option<&str>| declared_pixels(style, name, raw);
        let (width, height) = (
            element.attr(local_name!("width")),
            element.attr(local_name!("height")),
        );
        // Une icône : le texte n'y tiendrait pas.
        let cramped = pixels("width", width).is_some_and(|it| it < 48.0)
            || pixels("height", height).is_some_and(|it| it < 16.0);
        if text.is_empty() || cramped {
            return None;
        }
        // Dans le texte du style : `compress` l'y relit.
        let mut whole = style.to_owned();
        for (name, raw) in [("width", width), ("height", height)] {
            if declaration(style, name).is_none()
                && let Some(raw) = raw.map(str::trim)
            {
                let number = raw.trim_end_matches("px").trim_end_matches('%');
                if number
                    .parse::<f32>()
                    .is_ok_and(|it| it.is_finite() && it > 0.0)
                {
                    let unit = if raw.ends_with('%') { "%" } else { "px" };
                    whole.push_str(&format!(";{name}:{number}{unit}"));
                }
            }
        }
        Some(Self {
            text,
            placed: declaration(style, "display")
                .is_some_and(|it| it != "inline" && !it.contains("image")),
            style: whole,
        })
    }
}

/// La dernière valeur d'une propriété dans un attribut `style`, en minuscules et sans son
/// `!important`.
fn declaration(style: &str, wanted: &str) -> Option<String> {
    style
        .split(';')
        .filter_map(|it| it.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case(wanted))
        .map(|(_, value)| {
            let value = value.trim().to_ascii_lowercase();
            value
                .strip_suffix("!important")
                .map_or(value.as_str(), str::trim_end)
                .to_owned()
        })
        .next_back()
}

/// Une longueur en pixels, donnée par le style ou, à défaut, par l'attribut de même rôle.
fn declared_pixels(style: &str, name: &str, attribute: Option<&str>) -> Option<f32> {
    let pixels = match declaration(style, name) {
        Some(value) => {
            if let Some(number) = value.strip_suffix("px") {
                number.trim().parse().ok()
            } else if let Some(number) = value.strip_suffix("pt") {
                number.trim().parse::<f32>().ok().map(|it| it * 4.0 / 3.0)
            } else {
                None
            }
        }
        None => attribute.and_then(|value| value.trim().trim_end_matches("px").parse().ok()),
    };
    pixels.filter(|it: &f32| it.is_finite() && *it >= 0.0)
}

/// Réécrit les `bgcolor` que le moteur lit mal : `#fff`, qu'il prend pour `#0f0f0f` — du texte noir
/// sur du noir —, un nom de couleur ou un hexadécimal sans dièse, qu'il ignore, et une valeur à
/// caractères multi-octets, sur laquelle il panique.
fn settle_background_colors(doc: &mut BaseDocument) {
    let found: Vec<(NodeId, Background)> = elements(doc, |_| true)
        .into_iter()
        .filter_map(|id| {
            let element = doc.get_node(id)?.element_data()?;
            let value = element.attr(local_name!("bgcolor"))?;
            let sound = value.len() == 7
                && value.starts_with('#')
                && value[1..].bytes().all(|b| b.is_ascii_hexdigit());
            if sound {
                return None;
            }
            let style = element.attr(local_name!("style")).unwrap_or_default();
            let settled = legacy_color(value);
            let overruled = declaration(style, "background-color").is_some();
            Some((
                id,
                if overruled {
                    Background::Nothing
                } else {
                    settled
                },
            ))
        })
        .collect();
    let mut mutator = doc.mutate();
    for (id, settled) in found {
        mutator.clear_attribute(id, attribute(local_name!("bgcolor")));
        if let Background::Color(color) = settled {
            mutator.set_style_property(id, "background-color", &color);
        }
    }
}

/// Ce qu'un `bgcolor` devient.
#[derive(Debug, PartialEq, Eq)]
enum Background {
    /// Une couleur CSS.
    Color(String),
    /// Rien à peindre.
    Nothing,
}

/// Les « règles d'analyse d'une valeur de couleur héritée » du HTML, moins les cas où elles
/// inventent une couleur à partir d'un mot quelconque.
fn legacy_color(value: &str) -> Background {
    let value = value.trim();
    let digits = value.strip_prefix('#').unwrap_or(value);
    let hexadecimal = digits.bytes().all(|b| b.is_ascii_hexdigit());
    match digits.len() {
        3 | 6 if hexadecimal => Background::Color(format!("#{digits}")),
        3..=24 if value.bytes().all(|b| b.is_ascii_alphabetic()) => {
            Background::Color(value.to_ascii_lowercase())
        }
        _ => Background::Nothing,
    }
}

/// Le `color` d'un `<font>`, que le moteur ignore : beaucoup de signatures et de réponses citées
/// s'en servent.
fn color_fonts(doc: &mut BaseDocument) {
    let found: Vec<(NodeId, String)> = elements(doc, |name| name == "font")
        .into_iter()
        .filter_map(|id| {
            let element = doc.get_node(id)?.element_data()?;
            let style = element.attr(local_name!("style")).unwrap_or_default();
            match legacy_color(element.attr(local_name!("color"))?) {
                Background::Color(color) if declaration(style, "color").is_none() => {
                    Some((id, color))
                }
                _ => None,
            }
        })
        .collect();
    let mut mutator = doc.mutate();
    for (id, color) in found {
        mutator.set_style_property(id, "color", &color);
    }
}

/// Sépare les bordures d'un tableau `border-collapse: collapse` dont les cellules n'ont pas toutes
/// la même.
///
/// Le moteur y trace partout la bordure de la **première** cellule : le trait qui souligne une
/// ligne, ou qui borde une citation, disparaît. Séparées et sans espacement, chacune garde la
/// sienne ; le prix est un trait double entre deux cellules qui en ont chacune un.
fn separate_borders(doc: &mut BaseDocument) {
    let collapsed: Vec<NodeId> = elements(doc, |name| name == "table")
        .into_iter()
        .filter(|&id| {
            doc.get_node(id)
                .and_then(|node| node.attr(local_name!("style")))
                .and_then(|style| declaration(style, "border-collapse"))
                .is_some_and(|it| it == "collapse")
                && !same_borders(doc, id)
        })
        .collect();
    let mut mutator = doc.mutate();
    for id in collapsed {
        mutator.set_style_property(id, "border-collapse", "separate");
        mutator.set_style_property(id, "border-spacing", "0");
    }
}

/// Les cellules d'un tableau dans l'ordre du document, sans entrer dans ceux qu'il contient.
fn cells_of(doc: &BaseDocument, table: NodeId) -> Vec<NodeId> {
    let mut found = Vec::new();
    let mut stack: Vec<NodeId> = doc
        .get_node(table)
        .map(|node| node.children.iter().rev().copied().collect())
        .unwrap_or_default();
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        match node.element_data().map(|element| &*element.name.local) {
            Some("td" | "th") => found.push(id),
            Some("table") | None => {}
            Some(_) => stack.extend(node.children.iter().rev()),
        }
    }
    found
}

/// Retire la largeur des cellules qui couvrent plusieurs colonnes, quand d'autres disent celle des
/// colonnes : le moteur la donne tout entière à la première, et pousse les autres hors de l'image.
fn free_spanned_columns(doc: &mut BaseDocument) {
    let mut freed = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let (mut spanning, mut informed) = (Vec::new(), false);
        for id in cells_of(doc, table) {
            let Some(element) = doc.get_node(id).and_then(|node| node.element_data()) else {
                continue;
            };
            let style = element.attr(local_name!("style")).unwrap_or_default();
            let sized = element.attr(local_name!("width")).is_some()
                || declaration(style, "width").is_some();
            let spans = element
                .attr(local_name!("colspan"))
                .and_then(|it| it.trim().parse::<u32>().ok())
                .is_some_and(|it| it > 1);
            if sized && spans {
                spanning.push(id);
            } else if sized {
                informed = true;
            }
        }
        if informed {
            freed.extend(spanning);
        }
    }
    let mut mutator = doc.mutate();
    for id in freed {
        mutator.clear_attribute(id, attribute(local_name!("width")));
        mutator.set_style_property(id, "width", "auto");
    }
}

/// Les largeurs des colonnes d'un tableau, d'après **toutes** ses lignes, marge intérieure comprise.
/// `None` : aucune cellule ne la dit en pixels. Le second nombre dit si la première ligne suffisait.
fn column_widths(doc: &BaseDocument, table: NodeId) -> (Vec<Option<f32>>, bool) {
    let mut widths: Vec<Option<f32>> = Vec::new();
    let mut from_first: Option<Vec<Option<f32>>> = None;
    // Pour chaque colonne, le nombre de lignes qu'une cellule d'au-dessus occupe encore.
    let mut held: Vec<u32> = Vec::new();
    let (mut row, mut column) = (None, 0_usize);
    for id in cells_of(doc, table) {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        let Some(element) = node.element_data() else {
            continue;
        };
        if row != node.parent {
            if row.is_some() {
                held.iter_mut().for_each(|it| *it = it.saturating_sub(1));
                from_first.get_or_insert_with(|| widths.clone());
            }
            (row, column) = (node.parent, 0);
        }
        let span = |name| {
            element
                .attr(name)
                .and_then(|it| it.trim().parse::<u32>().ok())
                .map_or(1, |it| it.clamp(1, SPAN_CAP))
        };
        let (columns, rows) = (span(local_name!("colspan")), span(local_name!("rowspan")));
        while held.get(column).is_some_and(|it| *it > 0) {
            column += 1;
        }
        let end = column + columns as usize;
        if end > COLUMNS_CAP {
            return (Vec::new(), true);
        }
        if widths.len() < end {
            widths.resize(end, None);
            held.resize(end, 0);
        }
        held[column..end].fill(rows);
        if columns == 1 {
            let style = element.attr(local_name!("style")).unwrap_or_default();
            let width = declared_pixels(style, "width", element.attr(local_name!("width")));
            if let Some(width) = width.filter(|it| *it > 0.0) {
                let whole = width + side_paddings(doc, node.parent, style);
                widths[column] = Some(widths[column].map_or(whole, |it: f32| it.max(whole)));
            }
        }
        column = end;
    }
    // Une seule ligne : elle a tout dit.
    let enough = from_first.is_none_or(|mut first| {
        first.resize(widths.len(), None);
        first == widths
    });
    (widths, enough)
}

/// Les plafonds du relevé des colonnes : un `colspan` hostile vaut 65 535.
const SPAN_CAP: u32 = 1_000;
const COLUMNS_CAP: usize = 1_000;

/// Les marges intérieures gauche et droite d'une cellule.
fn side_paddings(doc: &BaseDocument, row: Option<NodeId>, style: &str) -> f32 {
    let given = row
        .and_then(|row| cell_padding(doc, row))
        .map_or(1.0, f32::from);
    let shorthand = declaration(style, "padding").map(|it| {
        let parts: Vec<&str> = it.split_ascii_whitespace().collect();
        let of = |at: usize| {
            parts
                .get(at)
                .and_then(|it| it.trim_end_matches("px").parse::<f32>().ok())
                .unwrap_or(0.0)
        };
        match parts.len() {
            0 => (0.0, 0.0),
            1 => (of(0), of(0)),
            2 | 3 => (of(1), of(1)),
            _ => (of(3), of(1)),
        }
    });
    let (left, right) = shorthand.unwrap_or((given, given));
    declared_pixels(style, "padding-left", None).unwrap_or(left)
        + declared_pixels(style, "padding-right", None).unwrap_or(right)
}

/// Vrai si le tableau dit sa largeur.
fn has_width(element: &ElementData) -> bool {
    let style = element.attr(local_name!("style")).unwrap_or_default();
    match declaration(style, "width") {
        Some(it) => it != "auto",
        None => element.attr(local_name!("width")).is_some(),
    }
}

/// La plus large colonne, quand toutes ont une largeur et que le tableau a la sienne : c'est elle
/// qui doit céder ou prendre la différence, le moteur tenant ces largeurs pour exactes.
fn yielding(widths: &[Option<f32>]) -> Option<usize> {
    if widths.iter().any(Option::is_none) {
        return None;
    }
    (0..widths.len()).max_by(|&a, &b| {
        widths[a]
            .partial_cmp(&widths[b])
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

/// Dit au moteur la largeur des colonnes que la première ligne tait : il ne regarde qu'elle, et une
/// ligne d'espacement en `colspan` en tête de tableau répartissait donc tout au hasard du contenu.
fn describe_columns(doc: &mut BaseDocument) {
    let mut described = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let Some(node) = doc.get_node(table) else {
            continue;
        };
        let Some(element) = node.element_data() else {
            continue;
        };
        let style = element.attr(local_name!("style")).unwrap_or_default();
        let (Some(&first), false) = (
            node.children.first(),
            declaration(style, "table-layout").is_some_and(|it| it == "fixed"),
        ) else {
            continue;
        };
        let own_columns = node.children.iter().any(|&child| {
            doc.get_node(child)
                .and_then(|child| child.element_data())
                .is_some_and(|it| matches!(&*it.name.local, "col" | "colgroup"))
        });
        let (mut widths, enough) = column_widths(doc, table);
        if own_columns || enough {
            continue;
        }
        if has_width(element)
            && let Some(at) = yielding(&widths)
        {
            widths[at] = None;
        }
        described.push((first, widths));
    }
    let mut mutator = doc.mutate();
    for (first, widths) in described {
        let named = |name| QualName::new(None, ns!(html), name);
        let group = mutator.create_element(named(local_name!("colgroup")), Vec::new());
        for width in widths {
            let column = mutator.create_element(named(local_name!("col")), Vec::new());
            if let Some(width) = width {
                mutator.set_style_property(column, "width", &format!("{width}px"));
            }
            mutator.append_children(group, &[column]);
        }
        mutator.insert_nodes_before(first, &[group]);
    }
}

/// La largeur qu'il faudrait à un tableau pour contenir ses cellules, si elles dépassent.
fn needed_width(doc: &BaseDocument, table: NodeId) -> Option<f64> {
    let own = doc.get_client_bounding_rect(table)?;
    let (mut left, mut right) = (f64::MAX, f64::MIN);
    for cell in cells_of(doc, table) {
        if let Some(it) = doc.get_client_bounding_rect(cell)
            && it.width > 0.0
        {
            left = left.min(it.x);
            right = right.max(it.x + it.width);
        }
    }
    // Le bord droit vaut le gauche : la bordure et la marge intérieure du tableau.
    (right > own.x + own.width + 1.0).then(|| right - own.x + (left - own.x).max(0.0))
}

/// Vrai si ce nœud, ou l'un de ceux qui le contiennent, est de cet ensemble.
fn within_any(doc: &BaseDocument, id: NodeId, set: &HashSet<NodeId>) -> bool {
    let mut at = Some(id);
    while let Some(id) = at {
        if set.contains(&id) {
            return true;
        }
        at = doc.get_node(id).and_then(|node| node.parent);
    }
    false
}

/// Fait céder ce qu'un navigateur laisse céder, dans un message qui déborde : l'image dont la
/// largeur est plafonnée à celle de sa cellule — le moteur l'impose au tableau qui la contient —, et
/// la plus large colonne d'un tableau dont la somme des largeurs dépasse la sienne. Vrai si quelque
/// chose a changé.
fn compress(doc: &mut BaseDocument, captions: &HashSet<NodeId>) -> bool {
    let mut images = Vec::new();
    for id in elements(doc, |name| name == "img")
        .into_iter()
        .chain(captions.iter().copied())
    {
        let Some(element) = doc.get_node(id).and_then(|node| node.element_data()) else {
            continue;
        };
        let style = element.attr(local_name!("style")).unwrap_or_default();
        let capped = captions.contains(&id)
            || declaration(style, "max-width").is_some_and(|it| it.ends_with('%'));
        let width = declared_pixels(style, "width", element.attr(local_name!("width")));
        if let (true, Some(width)) = (capped, width.filter(|it| *it > 0.0)) {
            images.push((id, width));
        }
    }
    let overflowing: HashSet<NodeId> = elements(doc, |name| name == "table")
        .into_iter()
        .filter(|&table| needed_width(doc, table).is_some())
        .collect();
    let mut cells = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let sized = doc
            .get_node(table)
            .and_then(|node| node.element_data())
            .is_some_and(has_width);
        // Le débordement se voit souvent plus haut : un tableau à 100 % s'élargit avec sa cellule,
        // et c'est celui qui le contient qui dépasse.
        if !sized || !within_any(doc, table, &overflowing) {
            continue;
        }
        let (widths, _) = column_widths(doc, table);
        if let Some(at) = yielding(&widths) {
            // Seules les cellules de la première ligne portent une largeur que le moteur lit.
            let all = cells_of(doc, table);
            let row = all
                .first()
                .and_then(|&id| doc.get_node(id))
                .and_then(|it| it.parent);
            let first: Vec<NodeId> = all
                .into_iter()
                .filter(|&id| doc.get_node(id).and_then(|it| it.parent) == row)
                .collect();
            if first.len() == widths.len() {
                cells.extend(first.get(at).copied());
            }
        }
    }
    let changed = !images.is_empty() || !cells.is_empty();
    let mut mutator = doc.mutate();
    for (id, width) in images {
        mutator.set_style_property(id, "width", "100%");
        mutator.set_style_property(id, "max-width", &format!("{width}px"));
    }
    for id in cells {
        mutator.clear_attribute(id, attribute(local_name!("width")));
        mutator.set_style_property(id, "width", "auto");
    }
    changed
}

/// Élargit chaque tableau dont les cellules dépassent : un tableau n'est jamais plus étroit que son
/// contenu insécable, et le moteur l'oublie. Son fond s'arrêtait au milieu d'un bouton, et le
/// tableau flottant d'à côté le recouvrait. Vrai si quelque chose a changé.
fn widen_tables(doc: &mut BaseDocument) -> bool {
    let mut wider = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let fixed = doc
            .get_node(table)
            .and_then(|node| node.attr(local_name!("style")))
            .and_then(|style| declaration(style, "table-layout"))
            .is_some_and(|it| it == "fixed");
        if !fixed && let Some(width) = needed_width(doc, table) {
            wider.push((table, width));
        }
    }
    let changed = !wider.is_empty();
    let mut mutator = doc.mutate();
    for (id, width) in wider {
        mutator.set_style_property(id, "min-width", &format!("{}px", width.ceil()));
    }
    changed
}

/// Deux écritures que le moteur rend mal. Le trait d'un seul côté avec des coins arrondis, qu'il ne
/// peint pas : le trait compte plus que l'arrondi. Et le bouton `inline-block` large de 100 %, seul
/// dans sa cellule, dont il oublie le texte en mesurant celle-ci : en bloc, c'est le même dessin.
fn settle_boxes(doc: &mut BaseDocument) {
    let mut changes: Vec<(NodeId, &str, &str)> = Vec::new();
    for id in elements(doc, |_| true) {
        let Some(element) = doc.get_node(id).and_then(|node| node.element_data()) else {
            continue;
        };
        let Some(style) = element.attr(local_name!("style")) else {
            continue;
        };
        let declared = |name| declaration(style, name).is_some();
        let one_sided = ["border-top", "border-right", "border-bottom", "border-left"]
            .into_iter()
            .any(declared)
            && !["border", "border-width", "border-style"]
                .into_iter()
                .any(declared);
        if one_sided && declared("border-radius") {
            changes.push((id, "border-radius", "0"));
        }
        if declaration(style, "display").is_some_and(|it| it == "inline-block")
            && declaration(style, "width").is_some_and(|it| it == "100%")
            // Plafonné, il ne remplit pas sa cellule : c'est l'alignement du texte qui le place.
            && !declared("max-width")
            && alone_in_a_cell(doc, id)
        {
            changes.push((id, "display", "block"));
            changes.push((id, "width", "auto"));
        }
    }
    let mut mutator = doc.mutate();
    for (id, name, value) in changes {
        mutator.set_style_property(id, name, value);
    }
}

/// Vrai si cet élément est le seul contenu d'une cellule, blancs mis à part.
fn alone_in_a_cell(doc: &BaseDocument, id: NodeId) -> bool {
    let Some(parent) = doc
        .get_node(id)
        .and_then(|node| node.parent)
        .and_then(|parent| doc.get_node(parent))
    else {
        return false;
    };
    parent
        .element_data()
        .is_some_and(|it| matches!(&*it.name.local, "td" | "th"))
        && parent.children.iter().all(|&child| {
            child == id
                || doc
                    .get_node(child)
                    .and_then(|child| child.text_data())
                    .is_some_and(|text| text.content.trim_ascii().is_empty())
        })
}

/// Vrai si toutes les cellules de ce tableau, sans entrer dans ceux qu'il contient, portent la même
/// bordure sur leurs quatre côtés, ou aucune.
fn same_borders(doc: &BaseDocument, table: NodeId) -> bool {
    let mut first: Option<String> = None;
    for id in cells_of(doc, table) {
        let Some(element) = doc.get_node(id).and_then(|node| node.element_data()) else {
            continue;
        };
        let borders: String = element
            .attr(local_name!("style"))
            .unwrap_or_default()
            .split(';')
            .map(|it| it.trim().to_ascii_lowercase())
            .filter(|it| it.starts_with("border") && !it.starts_with("border-radius"))
            .filter(|it| !it.starts_with("border-collapse") && !it.starts_with("border-spacing"))
            .collect::<Vec<_>>()
            .join(";");
        // Toute autre écriture que le raccourci peut distinguer les côtés.
        let by_side = borders
            .split(';')
            .any(|it| !it.is_empty() && !it.starts_with("border:"));
        if by_side || first.as_ref().is_some_and(|it| *it != borders) {
            return false;
        }
        first = Some(borders);
    }
    true
}

/// La place d'un élément dans un tableau, telle que son style ou sa balise la donne. L'assainisseur
/// ayant retiré les feuilles de style, les deux suffisent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Table,
    Group,
    Row,
    Cell,
    /// Une légende, une colonne : chez elle dans un tableau.
    Other,
    Hidden,
    /// Tout le reste.
    Flow,
}

fn role(element: &ElementData) -> Role {
    let style = element.attr(local_name!("style")).unwrap_or_default();
    match declaration(style, "display").as_deref() {
        Some("none") => Role::Hidden,
        Some("table" | "inline-table") => Role::Table,
        Some("table-row-group" | "table-header-group" | "table-footer-group") => Role::Group,
        Some("table-row") => Role::Row,
        Some("table-cell") => Role::Cell,
        Some("table-caption" | "table-column" | "table-column-group") => Role::Other,
        Some("block" | "inline" | "inline-block" | "flex" | "inline-flex" | "grid") => Role::Flow,
        _ => match &*element.name.local {
            "table" => Role::Table,
            "tbody" | "thead" | "tfoot" => Role::Group,
            "tr" => Role::Row,
            "td" | "th" => Role::Cell,
            "caption" | "col" | "colgroup" => Role::Other,
            _ => Role::Flow,
        },
    }
}

/// Construit les boîtes anonymes que CSS 2.1 §17.2.1 demande et que le moteur ne fait pas.
///
/// Sans elles, ce qui n'est pas une cellule dans une ligne **disparaît** : un `<td
/// style="display:block">`, courant dans les gabarits qui se replient sur un téléphone, emportait
/// son texte. Une suite de tels éléments est mise dans une cellule, comme un navigateur le fait ;
/// une ligne ou un groupe de lignes sorti de son rôle y est remis.
fn mend_tables(doc: &mut BaseDocument) {
    let mut displays: Vec<(NodeId, &str)> = Vec::new();
    let mut paddings: Vec<(NodeId, &str, String)> = Vec::new();
    let mut runs: Vec<Vec<NodeId>> = Vec::new();
    for id in elements(doc, |_| true) {
        let Some((node, element)) = doc
            .get_node(id)
            .and_then(|node| Some((node, node.element_data()?)))
        else {
            continue;
        };
        let mut own = role(element);
        if own == Role::Flow {
            match &*element.name.local {
                "tr" => {
                    displays.push((id, "table-row"));
                    own = Role::Row;
                }
                "tbody" | "thead" | "tfoot" => displays.push((id, "table-row-group")),
                _ => {}
            }
        }
        // Dans un tableau ou un groupe, une ligne et un groupe sont remis dans leur rôle
        // ci-dessus : seuls les autres éléments y sont égarés.
        let expected: &[&str] = match own {
            Role::Row => &[],
            Role::Table | Role::Group => &["tr", "tbody", "thead", "tfoot"],
            _ => continue,
        };
        let mut run = Vec::new();
        for &child in &node.children {
            let Some(child_node) = doc.get_node(child) else {
                continue;
            };
            let stray = match child_node.element_data() {
                Some(it) => role(it) == Role::Flow && !expected.contains(&&*it.name.local),
                // Des blancs entre deux égarés ne coupent pas la suite, et n'en font pas une.
                None => match child_node.text_data() {
                    Some(text) if text.content.trim_ascii().is_empty() => continue,
                    text => text.is_some(),
                },
            };
            if stray {
                if let Some(it) = child_node.element_data()
                    && matches!(&*it.name.local, "td" | "th")
                {
                    let style = it.attr(local_name!("style")).unwrap_or_default();
                    // Le moteur ne peint pas la marge intérieure verticale d'une boîte en ligne :
                    // un bouton écrit ainsi perdrait son fond.
                    if declaration(style, "display").as_deref() == Some("inline") {
                        displays.push((child, "inline-block"));
                    }
                    // La cellule anonyme s'interpose entre elle et le tableau, dont elle ne
                    // recevrait plus le `cellpadding`.
                    if let Some(padding) = cell_padding(doc, id)
                        && declaration(style, "padding").is_none()
                    {
                        for side in SIDES {
                            if declaration(style, side).is_none() {
                                paddings.push((child, side, format!("{padding}px")));
                            }
                        }
                    }
                }
                run.push(child);
            } else if !run.is_empty() {
                runs.push(std::mem::take(&mut run));
            }
        }
        if !run.is_empty() {
            runs.push(run);
        }
    }
    let mut mutator = doc.mutate();
    for (id, display) in displays {
        mutator.set_style_property(id, "display", display);
    }
    for (id, side, padding) in &paddings {
        mutator.set_style_property(*id, side, padding);
    }
    for run in runs {
        let Some(&first) = run.first() else {
            continue;
        };
        // Un `span` et non un `td` : la cellule anonyme n'a ni marge intérieure ni `cellpadding`.
        let cell = mutator.create_element(
            QualName::new(None, ns!(html), local_name!("span")),
            Vec::new(),
        );
        mutator.set_style_property(cell, "display", "table-cell");
        mutator.insert_nodes_before(first, &[cell]);
        mutator.append_children(cell, &run);
    }
}

const SIDES: [&str; 4] = [
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
];

/// Le `cellpadding` du tableau dont `row` est une ligne.
fn cell_padding(doc: &BaseDocument, row: NodeId) -> Option<u16> {
    let mut at = row;
    // Une ligne, son groupe, le tableau.
    for _ in 0..3 {
        let node = doc.get_node(at)?;
        if let Some(value) = node.attr(local_name!("cellpadding")) {
            return value.trim().trim_end_matches("px").parse().ok();
        }
        at = node.parent?;
    }
    None
}

/// Fait de la hauteur d'une cellule ce que CSS en fait : un minimum. Une cellule **vide** n'a pas
/// le défaut — exact et minimum s'y valent — et sert d'espaceur : on n'y touche pas.
fn relax_cell_heights(doc: &mut BaseDocument, cells: Cells) {
    if cells == Cells::Keep {
        return;
    }
    let found: Vec<(NodeId, Option<f32>)> = elements(doc, |name| name == "td" || name == "th")
        .into_iter()
        .filter_map(|id| {
            let node = doc.get_node(id)?;
            let element = node.element_data()?;
            let height = declared_pixels(
                element.attr(local_name!("style")).unwrap_or_default(),
                "height",
                element.attr(local_name!("height")),
            )?;
            let empty = node.children.iter().all(|&child| {
                doc.get_node(child).is_some_and(|child| {
                    child
                        .text_data()
                        .is_some_and(|text| text.content.trim_ascii().is_empty())
                })
            });
            (!empty).then_some((
                id,
                (cells == Cells::Minimum && height > 0.0).then_some(height),
            ))
        })
        .collect();
    let mut mutator = doc.mutate();
    for (id, minimum) in found {
        mutator.clear_attribute(id, attribute(local_name!("height")));
        mutator.set_style_property(id, "height", "auto");
        if let Some(minimum) = minimum {
            mutator.set_style_property(id, "min-height", &format!("{minimum}px"));
        }
    }
}

/// Un `f64` ramené dans `0..=max`.
fn pixels(value: f64, max: u32) -> u32 {
    if value.is_nan() {
        return 0;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let whole = value.clamp(0.0, f64::from(max)) as u32;
    whole
}

/// Les dimensions de l'image : tout le contenu, débordement compris, dans les plafonds.
///
/// **La marge de droite vaut celle de gauche.** Le `margin` par défaut du corps décale le contenu à
/// gauche ; ce qui dépasse à droite, un navigateur le laisse toucher le bord. Celle que
/// l'expéditeur a retirée ne nous le dit pas : `<body>` et son style ne passent pas l'assainisseur.
fn canvas(doc: &BaseDocument, asked: u32, scale: f32) -> (u32, u32, bool) {
    let content = *doc.root_element().scrollable_overflow();
    let mut right = content.x1.ceil();
    for body in elements(doc, |name| name == "body").into_iter().take(1) {
        if let (Some(at), Some(node)) = (doc.get_client_bounding_rect(body), doc.get_node(body)) {
            let margin = (at.x * f64::from(scale)).max(0.0);
            // Moins d'un pixel au-delà n'est qu'un arrondi : il ne vaut pas une seconde mise en page.
            let filled = margin + node.scrollable_overflow().x1 + margin;
            if filled >= f64::from(asked) + 1.0 {
                right = right.max(filled.ceil());
            }
        }
    }
    let width = pixels(right, MAX_WIDTH).max(asked);
    let wanted = pixels(content.y1.ceil(), u32::MAX).max(1);
    let most = u32::try_from(MAX_PIXELS / u64::from(width)).unwrap_or(u32::MAX);
    (width, wanted.min(most), wanted > most)
}

/// Les images d'un élément — ou ce qui les remplace — quand il ne contient rien d'autre à lire.
fn only_images(doc: &BaseDocument, id: NodeId, captions: &HashSet<NodeId>) -> Vec<NodeId> {
    let mut images = Vec::new();
    let mut stack = vec![id];
    while let Some(at) = stack.pop() {
        let Some(node) = doc.get_node(at) else {
            continue;
        };
        let is_image = captions.contains(&at)
            || node
                .element_data()
                .is_some_and(|it| &*it.name.local == "img");
        if is_image {
            images.push(at);
        } else if node
            .text_data()
            .is_some_and(|text| !text.content.trim_ascii().is_empty())
        {
            return Vec::new();
        } else {
            stack.extend(node.children.iter());
        }
    }
    images
}

/// Vrai pour un lien en ligne qui n'enveloppe que des tableaux : sa boîte prendrait la ligne entière,
/// eux non.
fn only_tables(doc: &BaseDocument, id: NodeId) -> bool {
    let Some(node) = doc.get_node(id) else {
        return false;
    };
    let mut tables = 0;
    for child in node
        .children
        .iter()
        .filter_map(|&child| doc.get_node(child))
    {
        match (child.element_data(), child.text_data()) {
            (Some(it), _) if &*it.name.local == "table" => tables += 1,
            (None, Some(text)) if text.content.trim_ascii().is_empty() => {}
            (None, None) => {}
            _ => return false,
        }
    }
    tables > 0
        && node
            .attr(local_name!("style"))
            .is_none_or(|style| declaration(style, "display").is_none_or(|it| it == "inline"))
}

/// Les liens et leurs rectangles.
fn links(
    doc: &BaseDocument,
    captions: &HashSet<NodeId>,
    scale: f32,
    width: u32,
    height: u32,
) -> Vec<(String, Vec<Rect>)> {
    let mut out = Vec::new();
    let (mut rects_left, mut urls_left) = (RECTS_CAP, URLS_CAP);
    for id in elements(doc, |name| name == "a") {
        let Some(url) = doc
            .get_node(id)
            .and_then(|node| node.attr(local_name!("href")))
            .and_then(|href| Url::parse(href.trim()).ok())
            .map(String::from)
            .filter(|url| acceptable_url(url))
        else {
            continue;
        };
        // Autour d'images seules, la surface est celle des images : la boîte du lien prendrait toute
        // la ligne, et un clic dans le vide à côté ouvrirait une page.
        let mut rects: Vec<Rect> = only_images(doc, id, captions)
            .into_iter()
            .flat_map(|image| rects_of(doc, image, f64::from(scale), width, height))
            .collect();
        if rects.is_empty() && !only_tables(doc, id) {
            rects = rects_of(doc, id, f64::from(scale), width, height);
        }
        if rects.is_empty() {
            // Un lien qui enveloppe des blocs — un tableau en guise de bouton — n'a pas de boîte
            // à lui : la surface à cliquer est celle de ce qu'il contient.
            let mut stack: Vec<NodeId> = doc
                .get_node(id)
                .map(|node| node.children.iter().copied().collect())
                .unwrap_or_default();
            while let Some(child) = stack.pop() {
                let found = rects_of(doc, child, f64::from(scale), width, height);
                if found.is_empty()
                    && let Some(node) = doc.get_node(child)
                {
                    stack.extend(node.children.iter());
                }
                rects.extend(found);
                if rects.len() > rects_left {
                    break;
                }
            }
        }
        if rects.is_empty() {
            continue;
        }
        if out.len() >= LINKS_CAP {
            break;
        }
        // Un lien démesuré ne se clique pas ; ceux qui le suivent, si.
        if rects.len() > rects_left || url.len() > urls_left {
            continue;
        }
        rects_left -= rects.len();
        urls_left -= url.len();
        out.push((url, rects));
    }
    out
}

/// Les rectangles d'un élément, dans l'image et non vides.
fn rects_of(doc: &BaseDocument, id: NodeId, scale: f64, width: u32, height: u32) -> Vec<Rect> {
    if doc
        .get_node(id)
        .is_none_or(|node| node.element_data().is_none())
    {
        return Vec::new();
    }
    doc.node_client_rects(id)
        .into_iter()
        .filter_map(|it| {
            let x = pixels((it.x * scale).floor(), width);
            let y = pixels((it.y * scale).floor(), height);
            let right = pixels(((it.x + it.width) * scale).ceil(), width);
            let bottom = pixels(((it.y + it.height) * scale).ceil(), height);
            (right > x && bottom > y && it.width > 0.0 && it.height > 0.0).then(|| Rect {
                x,
                y,
                width: right - x,
                height: bottom - y,
            })
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn page(html: &str) -> Page {
        Engine::default()
            .lay_out(html, Vec::new(), 400, 1.0)
            .unwrap()
    }

    /// Les adresses qui ne tiennent plus se perdent seules, sans emporter la fin du message.
    #[test]
    fn a_link_beyond_the_caps_does_not_silence_the_next_ones() {
        let long = |n: usize| {
            let path = "a".repeat(8_000);
            format!("<a href=\"https://x.invalid/{path}\">x</a> ").repeat(n)
        };
        let html = format!("{}<a href=\"https://fin.invalid/\">fin</a>", long(140));
        let links = page(&html).links;
        assert!(links.len() < 141, "le plafond doit avoir servi");
        assert_eq!(links.last().unwrap().0, "https://fin.invalid/");
    }

    fn painted(page: &mut Page, band: u32) -> Vec<u8> {
        let mut out = Vec::new();
        page.paint(band, |_, rgba| {
            out.extend_from_slice(rgba);
            Ok::<(), ()>(())
        })
        .unwrap();
        out
    }

    /// La première et la dernière ligne qui portent cette couleur.
    fn rows(page: &mut Page, color: [u8; 3]) -> Option<(usize, usize)> {
        let width = page.width as usize * 4;
        let rgba = painted(page, 2048);
        let mut found = rgba
            .chunks_exact(width)
            .enumerate()
            .filter(|(_, row)| row.chunks_exact(4).any(|it| it[..3] == color))
            .map(|(y, _)| y);
        let first = found.next()?;
        Some((first, found.next_back().unwrap_or(first)))
    }

    const RED: [u8; 3] = [255, 0, 0];
    const BLUE: [u8; 3] = [0, 0, 255];

    /// Peindre par bandes, c'est peindre : aucune couture, aux échelles d'un écran Windows.
    #[test]
    fn bands_are_the_page_cut_in_slices() {
        let html = format!(
            "<table border=1 cellpadding=3>{}</table>",
            "<tr><td bgcolor=#ffcc00 style='border-radius:7px'>Ligne <b>grasse</b> et un <a \
             href='https://x.invalid/'>lien</a></td></tr>"
                .repeat(40)
        );
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let engine = Engine::default();
            let mut page = engine.lay_out(&html, Vec::new(), 400, scale).unwrap();
            let whole = painted(&mut page, 60_000);
            assert!(page.height > 500);
            for band in [64, 97, 500] {
                let sliced = painted(&mut page, band);
                let wide = page.width as usize;
                let wrong: Vec<_> = whole
                    .chunks_exact(4)
                    .zip(sliced.chunks_exact(4))
                    .enumerate()
                    .filter(|(_, (a, b))| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 2))
                    .map(|(at, (a, b))| (at % wide, at / wide, a, b))
                    .collect();
                assert!(
                    wrong.is_empty(),
                    "échelle {scale}, bandes de {band} : {} pixels, dont {:?}",
                    wrong.len(),
                    &wrong[..wrong.len().min(8)]
                );
            }
        }
    }

    const SPACER_CELL: &str = "<table cellspacing=0 cellpadding=0><tr><td height=1 \
        bgcolor=#ff0000><div style='height:90px;width:50px'></div></td></tr>\
        <tr><td bgcolor=#0000ff><div style='height:10px;width:50px'></div></td></tr></table>";

    /// La hauteur d'une cellule est un minimum. Le contrôle : sans l'accommodement, le moteur
    /// écrase la première ligne à un pixel.
    #[test]
    fn a_cell_grows_with_its_content() {
        let mut fixed = page(SPACER_CELL);
        let (top, bottom) = rows(&mut fixed, RED).unwrap();
        assert_eq!(bottom - top + 1, 90);
        assert_eq!(rows(&mut fixed, BLUE).unwrap().0, bottom + 1);

        let mut broken = Engine::new(Cells::Keep)
            .lay_out(SPACER_CELL, Vec::new(), 400, 1.0)
            .unwrap();
        let (top, bottom) = rows(&mut broken, RED).unwrap();
        assert!(bottom - top < 5, "le moteur a changé : retirer Cells ?");
    }

    /// Une hauteur plus grande que le contenu reste tenue, et une cellule vide garde la sienne.
    #[test]
    fn a_tall_cell_and_a_spacer_keep_their_height() {
        for cell in [
            "<td width=30 height=70 bgcolor=#ff0000>x</td>",
            "<td width=30 style='height:70px' bgcolor=#ff0000> </td>",
            "<td width=30 style='height:52.5pt' height=3 bgcolor=#ff0000>x</td>",
        ] {
            let mut page = page(&format!(
                "<table cellspacing=0 cellpadding=0><tr>{cell}</table>"
            ));
            let (top, bottom) = rows(&mut page, RED).unwrap();
            assert_eq!(bottom - top + 1, 70, "{cell}");
        }
    }

    /// Ce qui n'est pas une cellule dans une ligne se voit quand même. Mesuré sans police : par la
    /// couleur de fond d'un bloc.
    #[test]
    fn a_cell_with_another_display_is_not_lost() {
        let block = "<div style='width:30px;height:20px;background-color:#ff0000'></div>";
        for (html, height) in [
            (
                format!("<table><tr><td style='display:block'>{block}</table>"),
                20,
            ),
            (
                format!("<table><tr><td style='display:inline-block'>{block}</table>"),
                20,
            ),
            (
                format!("<table><tr style='display:block'><td>{block}</table>"),
                20,
            ),
            (
                format!("<table><tbody style='display:block'><tr><td>{block}</table>"),
                20,
            ),
            (format!("<div style='display:table'>{block}</div>"), 20),
            // Deux blocs de suite s'empilent dans la même cellule.
            (
                format!(
                    "<table cellspacing=0 cellpadding=0><tr><td style='display:block'>{block}</td> \
                     <td style='display:block'>{block}</td></table>"
                ),
                40,
            ),
        ] {
            let mut page = page(&html);
            let (top, bottom) = rows(&mut page, RED).unwrap_or_else(|| panic!("perdu : {html}"));
            assert_eq!(bottom - top + 1, height, "{html}");
        }
        let hidden = format!("<table><tr><td style='display:none'>{block}</table>");
        assert!(rows(&mut page(&hidden), RED).is_none());
    }

    #[test]
    fn each_cell_of_a_collapsed_table_keeps_its_border() {
        let row = |style: &str| {
            format!("<tr><td style='{style}'><div style='width:60px;height:20px'></div></td></tr>")
        };
        let html = format!(
            "<table style='border-collapse:collapse'>{}{}</table>",
            row("padding:0"),
            row("border-top:3px solid #ff0000")
        );
        let (top, bottom) = rows(&mut page(&html), RED).unwrap();
        assert_eq!(bottom - top + 1, 3);
        // Une cellule seule, dont seul le côté gauche est tracé : pas de trait à droite.
        let one = row("border-style:none none none solid;border-width:3px;border-color:#ff0000");
        let mut quoted = page(&format!(
            "<table style='border-collapse:collapse'>{one}</table>"
        ));
        let line: Vec<u8> = painted(&mut quoted, 2048)
            .chunks_exact(400 * 4)
            .nth(20)
            .unwrap()
            .to_vec();
        assert_eq!(line.chunks_exact(4).filter(|it| it[..3] == RED).count(), 3);
        // Une grille uniforme reste réunie : un trait simple, pas un double.
        let grid = row("border:1px solid #ff0000").repeat(2);
        let html = format!("<table style='border-collapse:collapse'>{grid}</table>");
        assert!(same_borders_of(&html));
        assert!(rows(&mut page(&html), RED).is_some());
    }

    fn same_borders_of(html: &str) -> bool {
        let page = page(html);
        let table = elements(&page.doc, |name| name == "table")[0];
        same_borders(&page.doc, table)
    }

    /// La première abscisse et la largeur de cette couleur.
    fn columns(page: &mut Page, color: [u8; 3]) -> Option<(usize, usize)> {
        let width = page.width as usize;
        let rgba = painted(page, 2048);
        let mut found: Vec<usize> = rgba
            .chunks_exact(4)
            .enumerate()
            .filter(|(_, it)| it[..3] == color)
            .map(|(at, _)| at % width)
            .collect();
        found.sort_unstable();
        Some((*found.first()?, found.last()? - found.first()? + 1))
    }

    /// Une image plafonnée à sa cellule n'élargit pas le message.
    #[test]
    fn a_capped_image_yields_to_its_cell() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_pixel(600, 20, image::Rgb(RED))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let parts = vec![("i".to_owned(), png.into_inner())];
        for image in [
            "<img src='cid:i' width=600 style='max-width:100%'>",
            "<img src='cid:i' style='width:600px;max-width:100%;display:block'>",
            "<img alt='un titre' width=600 style='max-width:100%'>",
        ] {
            let html = format!(
                "<table width=300 cellspacing=0 cellpadding=0><tr>\
                 <td style='padding:0 20px'>{image}</td></tr></table>"
            );
            let mut page = Engine::default()
                .lay_out(&html, parts.clone(), 400, 1.0)
                .unwrap();
            assert_eq!(page.width, 400, "{image}");
            if page.images_missing == 0 {
                assert_eq!(columns(&mut page, RED), Some((28, 260)), "{image}");
            }
        }
        // Le contrôle : sans plafond, l'auteur l'a voulue large, et elle le reste.
        let html = "<table width=300><tr><td><img src='cid:i' width=600></table>";
        let page = Engine::default().lay_out(html, parts, 400, 1.0).unwrap();
        assert!(page.width > 600);
    }

    /// Ce qui a rétréci n'annonce plus sa largeur d'avant : pas de marge vide à droite.
    #[test]
    fn a_page_made_narrower_forgets_its_first_width() {
        let html = "<table style='width:100%;max-width:300px;margin:0 auto'><tr><td>\
            <table width=100%><tr><td style='padding:0 20px'><p>un texte</p></td></tr></table>\
            <img alt='un titre' style='width:600px;max-width:100%'></td></tr></table>";
        assert_eq!(page(html).width, 400);
    }

    /// Un message plus large que le volet garde à droite la marge qu'il a à gauche, et la page
    /// refaite à sa largeur aussi : c'est ce que fait la coquille pour le réduire.
    #[test]
    fn the_right_margin_equals_the_left_one() {
        // Très large, puis assez pour n'entamer que la marge.
        for (wide, natural) in [(600, 616), (388, 404)] {
            let html = format!(
                "<table width=100% cellspacing=0 cellpadding=0><tr><td align=center>\
                 <table width={wide} cellspacing=0 cellpadding=0><tr>\
                 <td bgcolor=#ff0000>x</td></tr></table></td></tr></table>"
            );
            for scale in [1.0, 1.5] {
                let mut width = 400;
                for _ in 0..2 {
                    let mut page = Engine::default()
                        .lay_out(&html, Vec::new(), width, scale)
                        .unwrap();
                    let real = |it: f32| (it * scale).round() as usize;
                    assert_eq!(
                        page.width as usize,
                        real(natural as f32),
                        "{wide} à {width}"
                    );
                    let (left, across) = columns(&mut page, RED).unwrap();
                    assert_eq!(left, real(8.0), "{wide} à {width}");
                    assert_eq!(across, real(wide as f32), "{wide} à {width}");
                    width = natural;
                }
            }
        }
        // Le contrôle : ce qui tient dans le volet n'est ni élargi, ni réduit.
        for html in [
            "<p>un</p>",
            "<table width=384 bgcolor=#ff0000><tr><td>x</table>",
        ] {
            assert_eq!(page(html).width, 400, "{html}");
        }
    }

    #[test]
    fn a_cell_as_wide_as_its_table_does_not_overflow() {
        let html = "<table width=384 cellspacing=0 cellpadding=0><tr>\
            <td width=384 bgcolor=#ff0000 style='padding:5px 30px'>x</td></tr></table>";
        let mut page = page(html);
        assert_eq!(page.width, 400);
        assert_eq!(columns(&mut page, RED), Some((8, 384)));
    }

    /// Une ligne d'espacement en tête ne cache pas la largeur des colonnes d'après.
    #[test]
    fn columns_are_read_from_every_row() {
        let row = "<tr><td width=24></td><td bgcolor=#ff0000><div style='height:9px'></div></td>\
            <td width=30></td></tr>";
        let table =
            |rows: &str| format!("<table width=300 cellspacing=0 cellpadding=0>{rows}</table>");
        let spaced = table(&format!("<tr><td colspan=3 height=12></td></tr>{row}"));
        assert_eq!(columns(&mut page(&spaced), RED), Some((32, 246)));
        assert_eq!(columns(&mut page(&table(row)), RED), Some((32, 246)));
        // Une cellule qui descend de la ligne du dessus décale les suivantes.
        let held = table(&format!(
            "<tr><td rowspan=2 width=10></td><td colspan=3></td></tr>{row}"
        ));
        assert_eq!(columns(&mut page(&held), RED), Some((42, 236)));
        // Un `colspan` démesuré ne coûte rien.
        assert!(page(&table("<tr><td colspan=65535></td></tr><tr><td width=9>")).width >= 400);
    }

    /// Deux boutons flottants plus larges que leur tableau se suivent, sans se recouvrir.
    #[test]
    fn a_table_is_never_narrower_than_its_content() {
        let button = |color: &str| {
            format!(
                "<table align=left width=60 cellspacing=0 cellpadding=0 bgcolor='{color}'><tr>\
                 <td><a style='display:inline-block;width:100%'>\
                 <div style='width:150px;height:10px'></div></a></td></tr></table>"
            )
        };
        let mut page = page(&format!("{}{}", button("#ff0000"), button("#0000ff")));
        assert_eq!(columns(&mut page, RED), Some((8, 150)));
        assert_eq!(columns(&mut page, BLUE), Some((158, 150)));
    }

    /// Le bouton plafonné reste centré par sa cellule.
    #[test]
    fn a_capped_button_stays_centred() {
        let mut page = page(
            "<table width=384 cellspacing=0 cellpadding=0><tr>\
             <td style='text-align:center'><a style='display:inline-block;width:100%;max-width:100px;background-color:#ff0000'>x</a>\
             </td></tr></table>",
        );
        assert_eq!(columns(&mut page, RED), Some((150, 100)));
    }

    #[test]
    fn a_spanning_cell_does_not_widen_the_first_column() {
        let html = "<table cellspacing=0 cellpadding=0><tr><td colspan=2 width=300>\
            <div style='height:5px'></div></td></tr><tr><td width=20></td>\
            <td width=280 bgcolor=#ff0000><div style='height:5px'></div></td></tr></table>";
        let mut page = page(html);
        let first_red = painted(&mut page, 2048)
            .chunks_exact(4)
            .position(|it| it[..3] == RED)
            .unwrap();
        assert_eq!(first_red % page.width as usize, 8 + 20);
        assert_eq!(page.width, 400, "rien ne déborde");
    }

    #[test]
    fn a_rounded_box_keeps_its_only_border() {
        let html = "<div style='border-left:4px solid #ff0000;border-radius:6px;height:20px'>";
        assert!(rows(&mut page(html), RED).is_some());
    }

    #[test]
    fn a_font_has_its_color() {
        let html = "<font color='#ff0000' size=7>MMM</font>";
        if rows(&mut page("<p style='font-size:40px'>MMM"), [0, 0, 0]).is_none() {
            eprintln!("aucune police : test sauté");
            return;
        }
        assert!(rows(&mut page(html), RED).is_some());
    }

    #[test]
    fn every_way_of_writing_a_background_color_is_read() {
        for color in ["#f00", "#FF0000", "red", "RED", "ff0000", " #ff0000 "] {
            let html = format!("<table bgcolor='{color}' width=30 height=30><tr><td></table>");
            assert!(rows(&mut page(&html), RED).is_some(), "{color}");
        }
        // Le moteur découpe la valeur par octets : une lettre accentuée le ferait paniquer.
        for color in ["#é0", "#ééé", "#", "", "é", "#12345678901234567890"] {
            let html = format!("<table bgcolor='{color}' width=30 height=30><tr><td></table>");
            assert!(rows(&mut page(&html), RED).is_none(), "{color}");
        }
    }

    const TRAPS: &str = r#"<link rel="stylesheet" href="http://x.invalid/c.css">
        <style>@import url(http://x.invalid/i.css); p { background: url(http://x.invalid/b.png) }</style>
        <img src="http://x.invalid/p.png"><img src="file:///C:/x.png">
        <iframe src="http://x.invalid/f"></iframe><p>texte</p>"#;

    /// La deuxième barrière tient seule : sans l'assainisseur, le moteur **demande**, et le
    /// fournisseur refuse. C'est aussi ce qui prouve que le zéro d'à côté compte quelque chose.
    #[test]
    fn the_provider_refuses_what_the_sanitiser_would_have_removed() {
        let engine = Engine::default();
        let raw = engine
            .lay_out_unsanitised(TRAPS, Vec::new(), 400, 1.0, 0)
            .unwrap();
        assert!(raw.refused >= 4, "{} demandes", raw.refused);

        let clean = page(TRAPS);
        assert_eq!(clean.refused, 0, "assaini, le moteur ne demande rien");
        assert_eq!(clean.images_remote, 1);
    }

    /// Un plafond par image, et un pour toutes : le moteur les garde décodées ensemble.
    #[test]
    fn inline_images_are_capped_one_by_one_and_together() {
        let png = |width, height| {
            let mut out = std::io::Cursor::new(Vec::new());
            image::GrayImage::new(width, height)
                .write_to(&mut out, image::ImageFormat::Png)
                .unwrap();
            out.into_inner()
        };
        let refused = |sizes: &[(u32, u32)]| {
            let parts: Vec<_> = sizes
                .iter()
                .enumerate()
                .map(|(at, &(width, height))| (format!("n{at}"), png(width, height)))
                .collect();
            let html: String = (0..parts.len())
                .map(|at| format!(r#"<img src="cid:n{at}" width="10" height="10">"#))
                .collect();
            let page = Engine::default().lay_out(&html, parts, 400, 1.0).unwrap();
            assert_eq!(page.images_missing, page.refused);
            page.refused
        };
        // 56 millions : au-delà du plafond d'une image, en deçà du total.
        assert_eq!(refused(&[(8_000, 7_000)]), 1);
        // 36 millions chacune : chacune passe, la seconde dépasse le total.
        assert_eq!(refused(&[(6_000, 6_000), (6_000, 6_000)]), 1);
        assert_eq!(refused(&[(6_000, 6_000)]), 0);
    }

    #[test]
    fn links_are_found_around_images_blocks_and_tables() {
        for (html, width, height) in [
            (
                "<a href='https://x.invalid/'><img alt='' width=80 height=30 style='display:block'></a>",
                80,
                30,
            ),
            (
                "<a href='https://x.invalid/' style='display:inline-block;width:80px;height:30px'></a>",
                80,
                30,
            ),
            (
                "<a href='https://x.invalid/'><table cellspacing=0 cellpadding=0><tr><td width=80 height=30></td></tr></table></a>",
                80,
                30,
            ),
        ] {
            let page = page(html);
            assert_eq!(page.links.len(), 1, "{html}");
            assert!(
                page.links[0]
                    .1
                    .iter()
                    .any(|it| it.width == width && it.height >= height),
                "{html} : {:?}",
                page.links[0].1
            );
        }
        for href in [
            "javascript:x",
            "data:text/html,x",
            "tel:1",
            "#a",
            "",
            "file:///x",
        ] {
            let html = format!("<a href='{href}' style='display:block;height:9px'>x</a>");
            assert!(page(&html).links.is_empty(), "{href}");
        }
    }

    #[test]
    fn parts_are_named_only_where_an_image_asks_for_them() {
        let parts = vec![("<a@b>".to_owned(), Vec::new())];
        let named = |html| stand_in_for_parts(html, &parts);
        assert_eq!(
            named(r#"é<img src="cid:a@b" alt=x>"#),
            r#"é<img src="data:image/x-mailview-part;0," alt=x>"#
        );
        assert_eq!(
            named("<img src=CID:a%40b><img src = 'cid:é'>"),
            "<img src=data:image/x-mailview-part;0,><img src = 'data:image/x-mailview-part;absent,'>"
        );
        for untouched in ["cid:a@b", "<a href='cid:a@b'>", "xcid:", "src cid:"] {
            assert_eq!(named(untouched), untouched);
        }
        // Un message qui écrit lui-même le type inventé n'atteint qu'une partie qui n'existe pas.
        assert_eq!(page("<img src='data:image/x-mailview-part;7,'>").refused, 1);
    }

    #[test]
    fn a_missing_image_leaves_its_text() {
        // Pas de police sur cette machine : rien à lire, donc rien à vérifier.
        if rows(&mut page("<p style='font-size:40px'>MMM"), [0, 0, 0]).is_none() {
            eprintln!("aucune police : test sauté");
            return;
        }
        let with = page("<img alt='Voir toutes les offres' width=200>");
        let without = page("<img alt='' width=200>");
        assert!(with.height > without.height);
        assert_eq!((with.images_missing, without.images_missing), (1, 1));
        // Cachée, elle le reste.
        let hidden = page("<img alt='Voir toutes les offres' style='display:none'>");
        assert!(hidden.height <= without.height);
    }

    #[test]
    fn depth_is_refused_before_the_engine_descends() {
        let deep = |n: usize| {
            Engine::default().lay_out_unsanitised(&"<div>".repeat(n), Vec::new(), 400, 1.0, 0)
        };
        assert_eq!(deep(50_000).err(), Some(Failure::TooComplex));
        assert!(deep(100).is_ok());
    }
}
