//! Relève la place des mots, des liens, des images et des blocs dans ce que le moteur dessine.
//!
//! ```text
//! mesurer <dossier des .html> <sortie> [filtre] [mode=minimum] [propre=<dossier>] [largeur=800]
//! ```
//!
//! Pour chaque `X.html` : `X.png` et `X.tsv`, au format du relevé du navigateur — `type, x, y,
//! largeur, hauteur, détail`, en pixels CSS. `propre` y écrit en plus le HTML assaini, à montrer au
//! navigateur : on compare alors le dessin seul. `mode=garder` retire l'accommodement de la hauteur
//! des cellules : c'est le contrôle négatif de la mesure.
//!
//! Rend dans ce processus, sans la borne de mémoire de l'enfant : **des mails inventés seulement**.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::PathBuf;

use blitz_dom::CopyStyleGetters as _;
use blitz_dom::{BaseDocument, NodeId, local_name};
use mailview::engine::{Cells, Engine, Page};

fn main() {
    // La mise en page descend l'arbre par récursion ; l'enfant a lui aussi une grande pile.
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(run)
        .expect("fil")
        .join()
        .expect("rendu");
}

fn run() {
    let mut paths = Vec::new();
    let (mut cells, mut clean, mut width) = (Cells::Minimum, None, 800);
    for argument in std::env::args().skip(1) {
        match argument.split_once('=') {
            Some(("mode", "garder")) => cells = Cells::Keep,
            Some(("mode", "minimum")) => cells = Cells::Minimum,
            Some(("propre", it)) => clean = Some(PathBuf::from(it)),
            Some(("largeur", it)) => width = it.parse().expect("largeur"),
            Some(_) => panic!("argument inconnu : {argument}"),
            None => paths.push(argument),
        }
    }
    let input = PathBuf::from(paths.first().expect("dossier des .html"));
    let output = PathBuf::from(paths.get(1).expect("sortie"));
    let filter = paths.get(2).cloned().unwrap_or_default();
    for folder in std::iter::once(&output).chain(&clean) {
        std::fs::create_dir_all(folder).expect("dossier de sortie");
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(&input)
        .expect("dossier lisible")
        .map(|it| it.expect("entrée").path())
        .filter(|it| it.extension().is_some_and(|it| it == "html"))
        .collect();
    files.sort();
    let engine = Engine::new(cells);
    let (mut done, mut failed) = (0, 0);
    for file in files {
        let name = file.file_stem().unwrap().to_string_lossy().into_owned();
        if !filter.is_empty() && !filter.split(',').any(|it| name.contains(it)) {
            continue;
        }
        let html = String::from_utf8_lossy(&std::fs::read(&file).unwrap()).into_owned();
        if let Some(clean) = &clean {
            let cleaned = mailhtml::clean(&html, mailhtml::Policy::default()).html;
            std::fs::write(clean.join(format!("{name}.html")), cleaned).unwrap();
        }
        let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut page = engine.lay_out(&html, Vec::new(), width, 1.0).ok()?;
            let survey = survey(&page);
            let mut rgba = Vec::new();
            page.paint(mailview::BAND_HEIGHT, |_, band| {
                rgba.extend_from_slice(band);
                Ok::<(), ()>(())
            })
            .ok()?;
            Some((survey, rgba, page.width, page.height))
        }));
        let Ok(Some((survey, rgba, wide, tall))) = drawn else {
            println!("{name} : ÉCHEC");
            failed += 1;
            continue;
        };
        std::fs::write(output.join(format!("{name}.tsv")), survey).unwrap();
        let png = output.join(format!("{name}.png"));
        image::save_buffer(png, &rgba, wide, tall, image::ColorType::Rgba8).unwrap();
        done += 1;
    }
    println!("{done} mails, {failed} échecs");
}

/// Un caractère posé, l'élément qui le porte, et la ligne de texte où il est.
struct Placed {
    bytes: std::ops::Range<usize>,
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    owner: NodeId,
    size: f32,
    line: usize,
    /// La police n'a pas ce caractère : un carré vide se dessine.
    absent: bool,
}

/// Les lignes du relevé.
struct Survey<'a> {
    doc: &'a BaseDocument,
    out: String,
    /// Les textes de remplacement : une image, pas des mots.
    captions: HashSet<NodeId>,
}

fn survey(page: &Page) -> String {
    let doc = page.document();
    let mut order = Vec::new();
    let mut stack = vec![doc.root_node().id];
    while let Some(id) = stack.pop() {
        if let Some(node) = doc.get_node(id) {
            order.push(id);
            stack.extend(node.children.iter().rev());
        }
    }
    let captions = order
        .iter()
        .copied()
        .filter(|&id| is_caption(doc, id))
        .collect();
    let mut survey = Survey {
        doc,
        out: format!(
            "page\t{0}\t600\t{0}\t{1}\tCSS1Compat\n",
            page.width, page.height
        ),
        captions,
    };
    survey.words(doc.root_element().id);
    for id in order {
        survey.element(id);
    }
    for (url, rects) in &page.links {
        for it in rects {
            let (x, y, w, h) = (it.x, it.y, it.width, it.height);
            let _ = writeln!(survey.out, "lien\t{x}\t{y}\t{w}\t{h}\t{url}");
        }
    }
    survey.out
}

type Color = (f32, f32, f32, f32);

fn css(color: Color) -> String {
    let byte = |it: f32| (it * 255.0).round();
    let (r, g, b) = (byte(color.0), byte(color.1), byte(color.2));
    if color.3 >= 1.0 {
        format!("rgb({r}, {g}, {b})")
    } else {
        format!("rgba({r}, {g}, {b}, {})", color.3)
    }
}

/// La couleur du texte et celle du fond.
fn colors(doc: &BaseDocument, id: NodeId) -> Option<(Color, Color)> {
    let node = doc.get_node(id)?;
    let styles = node.primary_styles()?;
    let text = styles.clone_color();
    let ground = styles
        .get_background()
        .background_color
        .resolve_to_absolute(&text)
        .into_srgb_legacy();
    let text = text.into_srgb_legacy();
    let (t, g) = (text.components, ground.components);
    Some(((t.0, t.1, t.2, text.alpha), (g.0, g.1, g.2, ground.alpha)))
}

/// Vrai pour ce que `set_aside_missing_images` met à la place d'une image absente.
fn is_caption(doc: &BaseDocument, id: NodeId) -> bool {
    let is_span = doc
        .get_node(id)
        .and_then(|node| node.element_data())
        .is_some_and(|it| it.name.local == local_name!("span"));
    is_span
        && colors(doc, id).is_some_and(|(text, ground)| {
            css(text) == "rgb(95, 99, 104)" && css(ground) == "rgb(236, 238, 241)"
        })
}

impl Survey<'_> {
    fn line(&mut self, kind: &str, at: [f64; 4], detail: &str) {
        let [x, y, w, h] = at;
        if w > 0.0 && h > 0.0 {
            let _ = writeln!(self.out, "{kind}\t{x:.2}\t{y:.2}\t{w:.2}\t{h:.2}\t{detail}");
        }
    }

    /// Les mots sous un nœud, dans l'ordre du document : l'arbre de **mise en page** est suivi, donc
    /// un texte que le moteur oublie n'est pas relevé.
    fn words(&mut self, id: NodeId) {
        let doc = self.doc;
        let Some(node) = doc.get_node(id) else {
            return;
        };
        if self.captions.contains(&id) {
            return;
        }
        let Some(inline) = node
            .element_data()
            .and_then(|it| it.inline_layout_data.as_deref())
        else {
            let children: Vec<NodeId> = match &*node.layout_children.borrow() {
                Some(it) => it.iter().copied().collect(),
                None => node.children.iter().copied().collect(),
            };
            for child in children {
                self.words(child);
            }
            return;
        };
        let Some(at) = doc.get_client_bounding_rect(id) else {
            return;
        };
        let own = node.unrounded_layout();
        let left = at.x + f64::from(own.padding.left + own.border.left);
        let top = at.y + f64::from(own.padding.top + own.border.top + inline.block_offset);
        let (layout, text) = (&inline.layout, inline.text.as_str());
        let scale = f64::from(layout.scale());

        let mut placed = Vec::new();
        for (row, line) in layout.lines().enumerate() {
            let baseline = f64::from(line.metrics().baseline);
            for run in line.runs() {
                let metrics = run.font_metrics();
                let (up, down) = (f64::from(metrics.ascent), f64::from(metrics.descent));
                let mut x = None;
                for cluster in run.visual_clusters() {
                    let from =
                        x.unwrap_or_else(|| f64::from(cluster.visual_offset().unwrap_or_default()));
                    let to = from + f64::from(cluster.advance());
                    x = Some(to);
                    placed.push(Placed {
                        bytes: cluster.text_range(),
                        left: left + from / scale,
                        top: top + (baseline - up) / scale,
                        right: left + to / scale,
                        bottom: top + (baseline + down) / scale,
                        owner: cluster.style().brush.id,
                        size: run.font_size(),
                        line: row,
                        absent: cluster.glyphs().any(|it| it.id == 0),
                    });
                }
            }
        }
        placed.sort_by_key(|it| it.bytes.start);
        let mut boxes: Vec<(usize, NodeId)> = layout
            .inline_boxes()
            .map(|it| (it.index, NodeId::from_u64(it.id)))
            .collect();
        boxes.sort_by_key(|it| it.0);
        let mut boxes = boxes.into_iter().peekable();

        let mut word: Vec<&Placed> = Vec::new();
        for it in &placed {
            while let Some((_, inner)) = boxes.next_if(|next| next.0 <= it.bytes.start) {
                self.word(text, &std::mem::take(&mut word));
                self.words(inner);
            }
            let part = text.get(it.bytes.clone()).unwrap_or_default();
            let blank = part
                .chars()
                .all(|c| c.is_whitespace() || c == blitz_dom::node::INLINE_BOX_CHAR);
            if blank || word.last().is_some_and(|last| last.owner != it.owner) {
                self.word(text, &std::mem::take(&mut word));
            }
            if !blank {
                word.push(it);
            }
        }
        self.word(text, &word);
        for (_, inner) in boxes {
            self.words(inner);
        }
    }

    /// Un mot : un rectangle par ligne de texte où il se trouve.
    fn word(&mut self, text: &str, parts: &[&Placed]) {
        let Some(first) = parts.first() else {
            return;
        };
        let whole: String = parts
            .iter()
            .map(|it| match it.absent {
                true => "□",
                false => text.get(it.bytes.clone()).unwrap_or_default(),
            })
            .collect();
        let color = colors(self.doc, first.owner)
            .map(|it| css(it.0))
            .unwrap_or_default();
        let detail = format!("{whole} {}px {color}", first.size);
        let mut kind = "mot";
        let mut pieces: Vec<&[&Placed]> = parts
            .chunk_by(|a, b| {
                // Dans une phrase aux deux sens de lecture, un mot peut être en deux morceaux.
                let touch = (a.right - b.left).abs() < 1.0 || (b.right - a.left).abs() < 1.0;
                a.line == b.line && touch
            })
            .collect();
        // De gauche à droite, comme la référence.
        pieces.sort_by(|a, b| {
            (a[0].line, a[0].left)
                .partial_cmp(&(b[0].line, b[0].left))
                .expect("un nombre")
        });
        for same in pieces {
            let x = same.iter().map(|it| it.left).fold(f64::MAX, f64::min);
            let y = same.iter().map(|it| it.top).fold(f64::MAX, f64::min);
            let right = same.iter().map(|it| it.right).fold(f64::MIN, f64::max);
            let bottom = same.iter().map(|it| it.bottom).fold(f64::MIN, f64::max);
            self.line(kind, [x, y, right - x, bottom - y], &detail);
            kind = "suite";
        }
    }

    /// L'image ou le bloc qu'est cet élément.
    fn element(&mut self, id: NodeId) {
        let doc = self.doc;
        let Some(node) = doc.get_node(id) else {
            return;
        };
        let Some(element) = node.element_data() else {
            return;
        };
        let Some(at) = doc.get_client_bounding_rect(id) else {
            return;
        };
        let at = [at.x, at.y, at.width, at.height];
        let tag = &*element.name.local;
        if self.captions.contains(&id) || tag == "img" {
            let loaded = element.raster_image_data().is_some();
            self.line("image", at, if loaded { "chargee" } else { "absente" });
            return;
        }
        let Some((_, ground)) = colors(doc, id) else {
            return;
        };
        let bordered = node.primary_styles().is_some_and(|styles| {
            let it = styles.get_border();
            [
                (it.border_top_width.0, it.border_top_style),
                (it.border_right_width.0, it.border_right_style),
                (it.border_bottom_width.0, it.border_bottom_style),
                (it.border_left_width.0, it.border_left_style),
            ]
            .into_iter()
            .any(|(width, style)| width.to_f32_px() > 0.0 && !style.none_or_hidden())
        });
        if ground.3 > 0.0 || bordered {
            let color = if ground.3 > 0.0 {
                css(ground)
            } else {
                "-".to_owned()
            };
            let edge = if bordered { " trait" } else { "" };
            self.line("bloc", at, &format!("{tag} {color}{edge}"));
        }
    }
}
