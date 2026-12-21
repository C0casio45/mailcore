//! Le rendu : du HTML hostile à des bandes de pixels. **Tourne dans l'enfant.**
//!
//! L'ordre est la garantie. Une seule chose précède l'assainisseur — [`stand_in_for_parts`], qui
//! ne fait que nommer autrement des images, et dont la sortie est assainie comme le reste. Après
//! lui, plus aucune retouche du texte : les accommodements se font sur l'arbre déjà analysé, où
//! une valeur d'attribut ne peut pas devenir une balise.
//!
//! Public seulement pour l'exemple de mesure et les tests : l'appelant passe par
//! [`crate::Viewer`].

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};

use anyrender::ImageRenderer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use base64::Engine as _;
use blitz_dom::{
    BULLET_FONT, BaseDocument, DocumentConfig, FontContext, NodeId, Point, QualName,
    UserAgentStylesheet, local_name, ns,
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
const HOUSE_CSS: &str = "html { background-color: #fff; }
img:not([src]) { background-color: #eceef1; }";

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
    /// que la deuxième barrière tient quand la première manque.
    ///
    /// # Errors
    ///
    /// Voir [`Engine::lay_out`].
    pub fn lay_out_unsanitised(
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
            ..DocumentConfig::default()
        };
        let mut doc = HtmlDocument::from_html(html, config);
        check_shape(&doc)?;
        // Les images sont servies pendant l'analyse ; ceci les range dans l'arbre.
        doc.handle_messages();
        let images_missing = set_aside_missing_images(&mut doc);
        relax_cell_heights(&mut doc, self.cells);
        doc.resolve(0.0);

        let (width, height, truncated) = canvas(&doc, asked);
        let links = links(&doc, scale, width, height);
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
            // ce qui tombe dans la fenêtre.
            self.doc.set_viewport_scroll(Point {
                x: 0.0,
                y: f64::from(y) / scale,
            });
            let mut renderer = VelloCpuImageRenderer::new(width, tall);
            let doc = &mut self.doc;
            renderer.render_to_vec(
                |scene| blitz_paint::paint_scene(scene, doc, scale, width, tall, 0, 0),
                &mut buffer,
            );
            emit(tall, &buffer)?;
            y += tall;
        }
        Ok(())
    }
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

/// Retire le `src` des images qui n'ont pas donné de pixels, et les compte : elles prennent toutes
/// le même emplacement neutre.
fn set_aside_missing_images(doc: &mut BaseDocument) -> u32 {
    let missing: Vec<NodeId> = elements(doc, |name| name == "img")
        .into_iter()
        .filter(|&id| {
            doc.get_node(id)
                .and_then(|node| node.element_data())
                .is_some_and(|element| element.raster_image_data().is_none())
        })
        .collect();
    let mut mutator = doc.mutate();
    for &id in &missing {
        mutator.clear_attribute(id, attribute(local_name!("src")));
    }
    drop(mutator);
    u32::try_from(missing.len()).unwrap_or(u32::MAX)
}

/// La hauteur en pixels qu'un attribut `style` ou `height` donne à une cellule.
fn declared_height(style: Option<&str>, attribute: Option<&str>) -> Option<f32> {
    let from_style = style.and_then(|style| {
        style
            .split(';')
            .filter_map(|declaration| declaration.split_once(':'))
            .filter(|(name, _)| name.trim().eq_ignore_ascii_case("height"))
            .map(|(_, value)| value.trim().to_ascii_lowercase())
            .next_back()
    });
    let pixels = match from_style {
        Some(value) => {
            let value = value.trim_end_matches("!important").trim_end();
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
            let height = declared_height(
                element.attr(local_name!("style")),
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
fn canvas(doc: &BaseDocument, asked: u32) -> (u32, u32, bool) {
    let content = *doc.root_element().scrollable_overflow();
    let width = pixels(content.x1.ceil(), MAX_WIDTH).max(asked);
    let wanted = pixels(content.y1.ceil(), u32::MAX).max(1);
    let most = u32::try_from(MAX_PIXELS / u64::from(width)).unwrap_or(u32::MAX);
    (width, wanted.min(most), wanted > most)
}

/// Les liens et leurs rectangles.
fn links(doc: &BaseDocument, scale: f32, width: u32, height: u32) -> Vec<(String, Vec<Rect>)> {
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
        let mut rects = rects_of(doc, id, f64::from(scale), width, height);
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
        if out.len() >= LINKS_CAP || rects.len() > rects_left || url.len() > urls_left {
            break;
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
