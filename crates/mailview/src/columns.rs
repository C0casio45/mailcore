//! La largeur des colonnes d'un tableau, comme un navigateur la calcule.
//!
//! Le moteur met un tableau en page comme une grille : il prend pour exactes les largeurs en pixels
//! de la **première** ligne, et ignore les pourcentages. Une colonne trop étroite laissait son texte
//! couvrir la suivante ; une largeur en pourcentage ne servait à rien. Or le courrier est fait de
//! tableaux. Ce module répartit donc les colonnes selon CSS 2.1 §17.5.2.2, dans l'ordre que suivent
//! les navigateurs, puis les dicte au moteur : un `<col>` par colonne, en pixels.
//!
//! Une seule descente : les largeurs que demande le contenu montent, celles qu'il reçoit descendent.
//! Tout ce qui est écrit dans l'arbre est un nombre calculé ici ; rien du message n'y est recopié.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use blitz_dom::node::SpecialElementData;
use blitz_dom::{BaseDocument, NodeId, QualName, local_name, ns};

use crate::Failure;
use crate::engine::{Role, attribute, declaration, elements, role};
use crate::lengths::LIMIT;

/// Le plafond d'un `colspan`, et celui des cases d'un tableau : un message hostile annonce 65 535
/// colonnes sur chacune de ses cellules. Au-delà, le moteur garde sa propre répartition.
pub(crate) const SPAN_CAP: usize = 1_000;
const SLOTS_CAP: usize = 200_000;
/// La largeur, en colonnes, sous laquelle un tableau est ramené en réduisant ses `colspan`.
const WIDE_CAP: usize = 2_000;
/// Au-delà, le moteur ne sait plus numéroter une ligne ou une colonne : il compte sur seize bits, signe
/// compris, et s'arrête quand le compte déborde.
const TRACKS_CAP: usize = 30_000;

/// Les éléments en ligne qu'un texte traverse.
pub(crate) const INLINE: [&str; 15] = [
    "a", "b", "strong", "i", "em", "u", "s", "span", "font", "big", "small", "sub", "sup", "code",
    "label",
];

/// Une longueur donnée par un style ou un attribut.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Length {
    Pixels(f32),
    Percent(f32),
}

impl Length {
    /// Les unités absolues, `em` et `rem`. Le reste — `calc()`, `auto` — vaut « non dite ».
    fn parse(raw: &str, font_size: f32) -> Option<Self> {
        let raw = raw.trim();
        let digits = raw
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '+' | '-')))
            .unwrap_or(raw.len());
        let number: f32 = raw.get(..digits)?.parse().ok()?;
        // Démesurée, elle vaut « non dite » : le moteur l'a oubliée aussi.
        if !(-LIMIT..=LIMIT).contains(&number) {
            return None;
        }
        let ratio = match raw.get(digits..)?.trim().to_ascii_lowercase().as_str() {
            "%" => return Some(Self::Percent(number)),
            "" | "px" => 1.0,
            "pt" => 4.0 / 3.0,
            "pc" => 16.0,
            "in" => 96.0,
            "cm" => 96.0 / 2.54,
            "mm" => 9.6 / 2.54,
            "em" => font_size,
            "ex" => font_size / 2.0,
            "rem" => 16.0,
            _ => return None,
        };
        Some(Self::Pixels(number * ratio))
    }

    fn pixels(self) -> Option<f32> {
        match self {
            Self::Pixels(it) => Some(it),
            Self::Percent(_) => None,
        }
    }
}

/// Le plus étroit et le plus large que demande un contenu.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Wants {
    min: f32,
    max: f32,
}

impl Wants {
    fn exactly(width: f32) -> Self {
        Self {
            min: width,
            max: width,
        }
    }
    fn plus(self, more: f32) -> Self {
        Self {
            min: (self.min + more).max(0.0),
            max: (self.max + more).max(0.0),
        }
    }
    /// L'un sous l'autre.
    fn over(self, other: Self) -> Self {
        Self {
            min: self.min.max(other.min),
            max: self.max.max(other.max),
        }
    }
}

/// Ce qu'une colonne demande.
#[derive(Debug, Clone, Copy, Default)]
struct Column {
    wants: Wants,
    pixels: Option<f32>,
    percent: Option<f32>,
}

impl Column {
    fn is_free(&self) -> bool {
        self.pixels.is_none() && self.percent.is_none()
    }
    fn state(&mut self, length: Length, extra: f32) {
        match length {
            Length::Percent(it) if it > 0.0 => {
                self.percent = Some(self.percent.map_or(it, |old| old.max(it)));
            }
            Length::Pixels(it) if it > 0.0 => {
                let it = it + extra;
                self.pixels = Some(self.pixels.map_or(it, |old| old.max(it)));
            }
            _ => {}
        }
    }
    /// La largeur qu'elle prend quand la place ne manque pas.
    fn ideal(&self) -> f32 {
        self.wants.min.max(self.pixels.unwrap_or(self.wants.max))
    }
}

struct Cell {
    id: NodeId,
    column: usize,
    span: usize,
    /// Les marges intérieures et les bordures que le moteur compte dans la cellule.
    inside: f32,
    wants: Wants,
}

struct Table {
    cells: Vec<Cell>,
    columns: Vec<Column>,
    /// L'espace entre deux colonnes, et tout ce qui n'est pas une colonne.
    spacing: f32,
    outside: f32,
    wants: Wants,
}

/// Les changements à faire dans l'arbre.
#[derive(Default)]
struct Changes {
    /// Les largeurs des colonnes de chaque tableau, et la largeur qu'il lui faut s'il est trop étroit.
    columns: Vec<(NodeId, Vec<f32>, Option<f32>)>,
}

/// Répartit les colonnes de tous les tableaux d'une page déjà mise en page une fois. Vrai si quelque
/// chose a changé, et qu'elle est donc à refaire.
pub(crate) fn settle(doc: &mut BaseDocument, captions: &HashSet<NodeId>, width: f32) -> bool {
    let mut survey = Survey {
        doc,
        captions,
        wants: HashMap::new(),
        tables: HashMap::new(),
        changes: Changes::default(),
    };
    let root = survey.doc.root_element().id;
    survey.wants(root);
    survey.spread(root, width);
    let changes = survey.changes;
    let changed = !changes.columns.is_empty();
    write(doc, changes);
    changed
}

fn write(doc: &mut BaseDocument, changes: Changes) {
    let mut old = Vec::new();
    let mut anchors = Vec::new();
    for (table, _, _) in &changes.columns {
        let children: &[NodeId] = doc.get_node(*table).map_or(&[], |it| &it.children);
        let is_column = |id: &NodeId| {
            doc.get_node(*id)
                .and_then(|it| it.element_data())
                .is_some_and(|it| matches!(&*it.name.local, "col" | "colgroup"))
        };
        anchors.push(children.iter().copied().find(|it| !is_column(it)));
        old.extend(children.iter().copied().filter(is_column));
    }
    let named = |name| QualName::new(None, ns!(html), name);
    let mut mutator = doc.mutate();
    for id in old {
        mutator.remove_and_drop_node(id);
    }
    for ((table, widths, minimum), anchor) in changes.columns.into_iter().zip(anchors) {
        let Some(anchor) = anchor else { continue };
        let group = mutator.create_element(named(local_name!("colgroup")), Vec::new());
        for width in widths {
            let column = mutator.create_element(named(local_name!("col")), Vec::new());
            // Zéro vaudrait « non dite ».
            let width = format!("{:.3}px", width.max(0.01));
            mutator.set_style_property(column, "width", &width);
            mutator.append_children(group, &[column]);
        }
        mutator.insert_nodes_before(anchor, &[group]);
        if let Some(minimum) = minimum {
            mutator.set_style_property(table, "min-width", &format!("{minimum:.3}px"));
        }
    }
}

/// Répartit `total` entre les colonnes, dans l'ordre des navigateurs : le minimum de chacune, puis
/// les pourcentages, puis les largeurs en pixels, puis le confort des autres, puis le reste.
fn distribute(columns: &[Column], total: f32) -> Vec<f32> {
    let least: Vec<f32> = columns.iter().map(|it| it.wants.min).collect();
    let mut left = 100.0_f32;
    let shares: Vec<Option<f32>> = columns
        .iter()
        .map(|it| {
            let share = it.percent?.min(left);
            left -= share;
            Some(share * total / 100.0)
        })
        .collect();
    let percents: Vec<f32> = least
        .iter()
        .zip(&shares)
        .map(|(least, share)| share.map_or(*least, |it| it.max(*least)))
        .collect();
    let fixed: Vec<f32> = columns
        .iter()
        .zip(&percents)
        .map(|(it, &so_far)| match it.pixels {
            Some(_) if it.percent.is_none() => it.ideal(),
            _ => so_far,
        })
        .collect();
    let easy: Vec<f32> = columns
        .iter()
        .zip(&fixed)
        .map(|(it, &so_far)| if it.is_free() { it.ideal() } else { so_far })
        .collect();
    let sum = |of: &[f32]| of.iter().sum::<f32>();
    let mut below = &least;
    if total <= sum(below) {
        return least;
    }
    for level in [&percents, &fixed, &easy] {
        let (low, high) = (sum(below), sum(level));
        if total < high {
            let part = (total - low) / (high - low);
            return below
                .iter()
                .zip(level)
                .map(|(low, high)| low + (high - low) * part)
                .collect();
        }
        below = level;
    }
    // Il reste de la place : aux colonnes libres d'abord, sinon à celles en pixels, sinon à toutes.
    let rest = total - sum(&easy);
    let free = columns.iter().any(Column::is_free);
    let sized = columns.iter().any(|it| it.percent.is_none());
    let takes = |it: &Column| {
        if free {
            it.is_free()
        } else {
            !sized || it.percent.is_none()
        }
    };
    let weights: Vec<f32> = columns
        .iter()
        .zip(&easy)
        .map(|(it, &width)| if takes(it) { width } else { 0.0 })
        .collect();
    let (whole, takers) = (sum(&weights), columns.iter().filter(|it| takes(it)).count());
    columns
        .iter()
        .zip(easy.iter().zip(&weights))
        .map(|(it, (&width, &weight))| {
            if whole > 0.0 {
                width + rest * weight / whole
            } else if takes(it) {
                #[allow(clippy::cast_precision_loss)]
                let count = takers.max(1) as f32;
                width + rest / count
            } else {
                width
            }
        })
        .collect()
}

/// Ce que l'arbre mis en page une première fois apprend.
struct Survey<'a> {
    doc: &'a BaseDocument,
    captions: &'a HashSet<NodeId>,
    wants: HashMap<NodeId, Wants>,
    tables: HashMap<NodeId, Table>,
    changes: Changes,
}

impl Survey<'_> {
    fn style(&self, id: NodeId) -> &str {
        self.doc
            .get_node(id)
            .and_then(|it| it.attr(local_name!("style")))
            .unwrap_or_default()
    }

    fn tag(&self, id: NodeId) -> &str {
        self.doc
            .get_node(id)
            .and_then(|it| it.element_data())
            .map_or("", |it| &*it.name.local)
    }

    fn font_size(&self, id: NodeId) -> f32 {
        self.doc
            .get_node(id)
            .and_then(|it| Some(it.primary_styles()?.get_font().font_size.used_size().px()))
            .unwrap_or(16.0)
    }

    /// Une longueur du style.
    fn declared(&self, id: NodeId, name: &str) -> Option<Length> {
        let value = declaration(self.style(id), name)?;
        Length::parse(&value, self.font_size(id))
    }

    /// La largeur demandée, par le style ou par l'attribut.
    fn width(&self, id: NodeId) -> Option<Length> {
        if declaration(self.style(id), "width").is_some() {
            return self.declared(id, "width");
        }
        let has_attribute = matches!(
            self.tag(id),
            "table" | "td" | "th" | "col" | "colgroup" | "img"
        );
        let raw = self
            .doc
            .get_node(id)
            .filter(|_| has_attribute)?
            .attr(local_name!("width"))?;
        // Un attribut se lit en pixels, quoi qui suive le nombre.
        let raw = raw.trim();
        let end = raw
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(raw.len());
        let number: f32 = raw.get(..end)?.parse().ok()?;
        (number > 0.0 && number <= LIMIT).then_some(if raw.get(end..)?.starts_with('%') {
            Length::Percent(number)
        } else {
            Length::Pixels(number)
        })
    }

    /// Les marges extérieures gauche et droite, en pixels ; `auto` vaut zéro.
    fn margins(&self, id: NodeId) -> f32 {
        let given = match self.tag(id) {
            "body" => (8.0, 8.0),
            "blockquote" | "figure" => (40.0, 40.0),
            "dd" => (40.0, 0.0),
            _ => (0.0, 0.0),
        };
        let size = self.font_size(id);
        let read = |raw: &str| {
            Length::parse(raw, size)
                .and_then(Length::pixels)
                .unwrap_or(0.0)
        };
        let style = self.style(id);
        let (left, right) = declaration(style, "margin").map_or(given, |it| {
            let parts: Vec<f32> = it.split_ascii_whitespace().map(read).collect();
            match parts.as_slice() {
                [] => given,
                [all] => (*all, *all),
                [_, sides] | [_, sides, _] => (*sides, *sides),
                [_, right, _, left, ..] => (*left, *right),
            }
        });
        let side = |name, short| declaration(style, name).map_or(short, |it| read(&it));
        side("margin-left", left) + side("margin-right", right)
    }

    /// Les marges intérieures et les bordures gauche et droite, telles que mises en page.
    fn inside(&self, id: NodeId) -> f32 {
        self.doc.get_node(id).map_or(0.0, |node| {
            let it = node.unrounded_layout();
            it.padding.left + it.padding.right + it.border.left + it.border.right
        })
    }

    fn children(&self, id: NodeId) -> Vec<NodeId> {
        let Some(node) = self.doc.get_node(id) else {
            return Vec::new();
        };
        match &*node.layout_children.borrow() {
            Some(it) => it.iter().copied().collect(),
            None => Vec::new(),
        }
    }

    fn floats(&self, id: NodeId) -> bool {
        self.doc
            .get_node(id)
            .and_then(|it| Some(it.primary_styles()?.get_box().get_float().is_floating()))
            .unwrap_or(false)
    }

    /// Vrai si le moteur le met en ligne, tel quel.
    fn is_plain(&self, id: NodeId) -> bool {
        self.doc
            .get_node(id)
            .and_then(|it| Some(it.primary_styles()?.get_box().display.is_inline_flow()))
            .unwrap_or(false)
    }

    /// Vrai si la largeur dite comprend déjà la marge intérieure et la bordure.
    fn is_whole(&self, id: NodeId) -> bool {
        declaration(self.style(id), "box-sizing").is_some_and(|it| it == "border-box")
    }

    /// Ce que demande une boîte, marges extérieures comprises.
    fn wants(&mut self, id: NodeId) -> Wants {
        if let Some(known) = self.wants.get(&id) {
            return *known;
        }
        let found = self.measure(id).plus(self.margins(id));
        self.wants.insert(id, found);
        found
    }

    fn measure(&mut self, id: NodeId) -> Wants {
        let (inside, width) = (self.inside(id), self.width(id));
        let caption = self.captions.contains(&id);
        if caption || self.tag(id) == "img" {
            let natural = self.doc.get_node(id).map_or(0.0, |node| {
                let raster = node.element_data().and_then(|it| it.raster_image_data());
                #[allow(clippy::cast_precision_loss)]
                raster
                    .filter(|_| node.attr(local_name!("height")).is_none())
                    .map_or_else(|| node.unrounded_layout().size.width, |it| it.width as f32)
            });
            let full = width.and_then(Length::pixels).unwrap_or(natural);
            // Une image plafonnée à sa cellule cède : elle ne demande rien au minimum.
            let yields = caption
                || matches!(width, Some(Length::Percent(_)))
                || matches!(self.declared(id, "max-width"), Some(Length::Percent(_)));
            let wants = Wants {
                min: if yields { 0.0 } else { full },
                max: full,
            };
            return self.bounded(id, wants, 0.0);
        }
        if self.is_table(id) {
            let wants = self.measure_table(id);
            return self.bounded(id, wants, 0.0);
        }
        let content = self.content(id);
        let wants = match width {
            Some(Length::Pixels(it)) if self.is_whole(id) => Wants::exactly((it - inside).max(0.0)),
            Some(Length::Pixels(it)) => Wants::exactly(it.max(0.0)),
            _ => content,
        };
        self.bounded(id, wants, inside)
    }

    /// Applique `min-width` et `max-width`, puis ajoute ce qui entoure le contenu.
    fn bounded(&self, id: NodeId, wants: Wants, inside: f32) -> Wants {
        let pixels = |name| self.declared(id, name).and_then(Length::pixels);
        let mut wants = wants;
        if let Some(most) = pixels("max-width") {
            wants.min = wants.min.min(most);
            wants.max = wants.max.min(most);
        }
        if let Some(least) = pixels("min-width") {
            wants.min = wants.min.max(least);
            wants.max = wants.max.max(least);
        }
        wants.plus(inside)
    }

    /// Ce que demande le contenu d'une boîte : son texte, ou ses blocs.
    fn content(&mut self, id: NodeId) -> Wants {
        let doc = self.doc;
        let children = self.children(id);
        let text = doc
            .get_node(id)
            .and_then(|it| it.element_data())
            .and_then(|it| it.inline_layout_data.as_deref());
        let Some(text) = text else {
            // Les flottants se rangent côte à côte tant qu'il y a la place.
            let (mut all, mut line) = (Wants::default(), 0.0);
            for child in children {
                let wants = self.wants(child);
                if self.floats(child) {
                    line += wants.max;
                    all.min = all.min.max(wants.min);
                    all.max = all.max.max(line);
                } else {
                    line = 0.0;
                    all = all.over(wants);
                }
            }
            return all;
        };
        let scale = text.layout.scale();
        if children.is_empty() {
            let it = text.layout.calculate_content_widths();
            return Wants {
                // Au pixel : la largeur finale est arrondie, et une ligne juste assez large se couperait.
                min: (it.min / scale).ceil(),
                max: (it.max / scale).ceil(),
            };
        }
        // Du texte et des boîtes : une boîte compte pour ce qu'elle demande, pas pour la place
        // qu'elle a reçue. Le moteur mesure l'inverse, et une boîte à 100 % ne rétrécirait jamais.
        let boxes: HashMap<u64, Wants> = children
            .iter()
            .map(|&child| (child.as_u64(), self.wants(child)))
            .collect();
        let nowrap = declaration(self.style(id), "white-space")
            .is_some_and(|it| it == "nowrap" || it == "pre")
            || doc
                .get_node(id)
                .is_some_and(|it| it.attr(local_name!("nowrap")).is_some());
        let at_byte: HashMap<usize, Wants> = text
            .layout
            .inline_boxes()
            .filter_map(|it| Some((it.index, *boxes.get(&it.id)?)))
            .collect();
        let (mut all, mut line, mut word) = (Wants::default(), 0.0_f32, 0.0_f32);
        let mut met = HashSet::new();
        for row in text.layout.lines() {
            for run in row.runs() {
                for cluster in run.clusters() {
                    let at = cluster.text_range().start;
                    let advance = cluster.advance() / scale;
                    if let Some(wants) = at_byte.get(&at) {
                        met.insert(at);
                        if !nowrap {
                            all.min = all.min.max(word);
                            word = 0.0;
                        }
                        all.min = all.min.max(wants.min);
                        line += wants.max;
                    } else if cluster.is_hard_line_break() {
                        all.min = all.min.max(word);
                        (line, word) = (0.0, 0.0);
                    } else {
                        line += advance;
                        if !nowrap
                            && cluster.is_space_or_nbsp()
                            && text.text.as_bytes().get(at) == Some(&b' ')
                        {
                            all.min = all.min.max(word);
                            word = 0.0;
                        } else {
                            word += advance;
                        }
                    }
                    all.max = all.max.max(line);
                }
            }
        }
        all.min = all.min.max(word);
        // Les flottants n'ont pas de caractère dans le texte.
        let mut beside = 0.0;
        for (at, wants) in &at_byte {
            if !met.contains(at) {
                all.min = all.min.max(wants.min);
                beside += wants.max;
            }
        }
        Wants {
            min: all.min.ceil(),
            max: (all.max + beside).max(all.min).ceil(),
        }
    }

    fn is_table(&self, id: NodeId) -> bool {
        self.doc
            .get_node(id)
            .and_then(|it| it.element_data())
            .is_some_and(|it| matches!(it.special_data, SpecialElementData::TableRoot(_)))
    }

    fn measure_table(&mut self, id: NodeId) -> Wants {
        let table = self.read_table(id);
        let wants = table.wants;
        let wants = match self.width(id) {
            Some(Length::Pixels(it)) => Wants::exactly(it.max(wants.min)),
            _ => wants,
        };
        self.tables.insert(id, table);
        wants
    }

    fn read_table(&mut self, id: NodeId) -> Table {
        let doc = self.doc;
        let mut table = Table {
            cells: Vec::new(),
            columns: Vec::new(),
            spacing: 0.0,
            outside: 0.0,
            wants: Wants::default(),
        };
        let Some(node) = doc.get_node(id) else {
            return table;
        };
        let Some(SpecialElementData::TableRoot(context)) =
            node.element_data().map(|it| &it.special_data)
        else {
            return table;
        };
        let context = Arc::clone(context);
        // Ce que le moteur a compté entre les colonnes et autour d'elles.
        let own = &context.style;
        let spacing = own.gap.width.into_raw().value();
        let around = [
            own.padding.left.into_raw(),
            own.padding.right.into_raw(),
            own.border.left.into_raw(),
            own.border.right.into_raw(),
        ]
        .iter()
        .map(|it| it.value())
        .sum::<f32>();
        let laid = node.unrounded_layout();
        let listed = places(
            doc,
            context.cells.iter().map(|it| (it.node_id, it.row)),
            SPAN_CAP,
        )
        .unwrap_or_default();
        let count = listed
            .iter()
            .map(|it| it.column + it.span)
            .max()
            .unwrap_or(0);
        if count == 0 {
            table.wants = Wants::exactly(laid.size.width);
            return table;
        }
        #[allow(clippy::cast_precision_loss)]
        let gaps = (count - 1) as f32 * spacing;
        table.spacing = spacing;
        table.outside = around + gaps;
        table.columns = vec![Column::default(); count];
        self.read_cols(id, &mut table.columns);
        for Place {
            id: cell,
            column,
            span,
        } in listed
        {
            let inside = self.inside(cell);
            let mut wants = self.content(cell);
            if doc
                .get_node(cell)
                .is_some_and(|it| it.attr(local_name!("nowrap")).is_some())
            {
                wants.min = wants.max;
            }
            table.cells.push(Cell {
                id: cell,
                column,
                span,
                inside,
                wants: self.bounded(cell, wants, inside),
            });
        }
        // Les cellules d'une colonne d'abord, puis les plus étroites des autres.
        table.cells.sort_by_key(|it| (it.span, it.column));
        for cell in &table.cells {
            let width = self.width(cell.id);
            let columns = &mut table.columns[cell.column..cell.column + cell.span];
            if let [column] = columns {
                column.wants = column.wants.over(cell.wants);
                if let Some(width) = width {
                    column.state(
                        width,
                        if self.is_whole(cell.id) {
                            0.0
                        } else {
                            cell.inside
                        },
                    );
                }
                continue;
            }
            spread_cell(columns, cell, width, spacing);
        }
        let sum = |of: fn(&Column) -> f32| table.columns.iter().map(of).sum::<f32>();
        let min = sum(|it| it.wants.min);
        let mut max = sum(Column::ideal).max(min);
        // Un pourcentage élargit le tableau jusqu'à ce que sa colonne ait la place qu'elle demande.
        let (mut left, mut others) = (100.0_f32, 0.0);
        for it in &table.columns {
            match it.percent {
                Some(share) => {
                    let share = share.min(left);
                    left -= share;
                    if share > 0.0 {
                        max = max.max((it.ideal() * 100.0 / share).min(LIMIT));
                    }
                }
                None => others += it.ideal(),
            }
        }
        if others > 0.0 && left < 100.0 {
            max = max.max(if left > 0.0 {
                (others * 100.0 / left).min(LIMIT)
            } else {
                LIMIT
            });
        }
        table.wants = Wants {
            min: min + table.outside,
            max: (max + table.outside).min(1.0e6),
        };
        table
    }

    /// Les largeurs que disent les `<col>`.
    fn read_cols(&self, table: NodeId, columns: &mut [Column]) {
        let mut stack: Vec<NodeId> = self
            .doc
            .get_node(table)
            .map(|it| it.children.iter().rev().copied().collect())
            .unwrap_or_default();
        let mut at = 0;
        while let Some(id) = stack.pop() {
            let Some(node) = self.doc.get_node(id) else {
                continue;
            };
            match self.tag(id) {
                "colgroup" => stack.extend(node.children.iter().rev()),
                "col" => {
                    let span = node
                        .attr(local_name!("span"))
                        .and_then(|it| it.trim().parse::<usize>().ok())
                        .map_or(1, |it| it.clamp(1, SPAN_CAP));
                    for column in columns.iter_mut().skip(at).take(span) {
                        if let Some(width) = self.width(id) {
                            column.state(width, 0.0);
                        }
                    }
                    at += span;
                }
                _ => {}
            }
        }
    }

    /// Donne sa largeur à une boîte et descend. `room` : la place dans celle qui la contient.
    fn spread(&mut self, id: NodeId, room: f32) {
        let room = (room - self.margins(id)).max(0.0);
        let inside = self.inside(id);
        let asked = match self.width(id) {
            Some(Length::Pixels(it)) => Some(it),
            Some(Length::Percent(it)) => Some(it * room / 100.0),
            None => None,
        };
        let bound = |name| {
            self.declared(id, name).map(|it| match it {
                Length::Pixels(it) => it,
                Length::Percent(it) => it * room / 100.0,
            })
        };
        let most = bound("max-width").unwrap_or(f32::MAX);
        let least = bound("min-width").unwrap_or(0.0);
        // Des tableaux emboîtés à plus de cent pour cent multiplieraient jusqu'à l'infini.
        let clamp = |it: f32| it.min(most).max(least).min(LIMIT);
        if self.is_table(id) {
            let Some(table) = self.tables.remove(&id) else {
                return;
            };
            self.spread_table(id, &table, asked.map(clamp), clamp(room));
            return;
        }
        let display = declaration(self.style(id), "display");
        let shrinks = self.floats(id)
            || display.as_ref().is_some_and(|it| it.starts_with("inline"))
            // Un `<font>` autour de blocs est resté en ligne : il prend toute la place.
            || display.is_none() && INLINE.contains(&self.tag(id)) && !self.is_plain(id);
        let inner = match asked {
            Some(it) if self.is_whole(id) => clamp(it) - inside,
            Some(it) => clamp(it),
            None if shrinks => {
                let most = self.wants(id).max - self.margins(id);
                clamp(room.min(most) - inside)
            }
            None => clamp(room - inside),
        };
        for child in self.children(id) {
            self.spread(child, inner.max(0.0));
        }
    }

    fn spread_table(&mut self, id: NodeId, table: &Table, asked: Option<f32>, room: f32) {
        let fixed = asked.is_some()
            && declaration(self.style(id), "table-layout").is_some_and(|it| it == "fixed");
        if table.columns.is_empty() || fixed {
            // La répartition du moteur : la première mise en page la donne.
            for child in self.children(id) {
                let own = self
                    .doc
                    .get_node(child)
                    .map_or(0.0, |it| it.unrounded_layout().size.width);
                for inner in self.children(child) {
                    self.spread(inner, (own - self.inside(child)).max(0.0));
                }
            }
            return;
        }
        let whole = asked
            .unwrap_or_else(|| room.min(table.wants.max))
            .max(table.wants.min);
        let widths = distribute(&table.columns, whole - table.outside);
        for cell in &table.cells {
            #[allow(clippy::cast_precision_loss)]
            let gaps = (cell.span - 1) as f32 * table.spacing;
            let own: f32 = widths[cell.column..cell.column + cell.span].iter().sum();
            for child in self.children(cell.id) {
                self.spread(child, (own + gaps - cell.inside).max(0.0));
            }
        }
        let narrow = asked.is_some_and(|it| it + 0.5 < whole);
        self.changes
            .columns
            .push((id, widths, narrow.then_some(whole)));
    }
}

/// Ce qu'une cellule qui couvre plusieurs colonnes demande de plus qu'elles, réparti entre elles :
/// aux colonnes libres d'abord, à proportion de ce qu'elles demandent déjà.
fn spread_cell(columns: &mut [Column], cell: &Cell, width: Option<Length>, spacing: f32) {
    #[allow(clippy::cast_precision_loss)]
    let gaps = (columns.len() - 1) as f32 * spacing;
    let mut wants = cell.wants.plus(-gaps);
    match width {
        Some(Length::Pixels(it)) if it > 0.0 => {
            wants.max = wants.min.max(it + cell.inside - gaps);
        }
        Some(Length::Percent(it)) if it > 0.0 => {
            let known: f32 = columns.iter().filter_map(|it| it.percent).sum();
            let ideal: f32 = columns
                .iter()
                .filter(|it| it.percent.is_none())
                .map(Column::ideal)
                .sum();
            #[allow(clippy::cast_precision_loss)]
            let open = columns.iter().filter(|it| it.percent.is_none()).count() as f32;
            if it > known {
                for column in columns.iter_mut().filter(|it| it.percent.is_none()) {
                    let part = if ideal > 0.0 {
                        column.ideal() / ideal
                    } else {
                        1.0 / open
                    };
                    column.percent = Some((it - known) * part);
                }
            }
        }
        _ => {}
    }
    let any_free = columns.iter().any(Column::is_free);
    let takes = |it: &Column| !any_free || it.is_free();
    let weight = |it: &Column| if takes(it) { it.ideal() } else { 0.0 };
    let whole: f32 = columns.iter().map(weight).sum();
    #[allow(clippy::cast_precision_loss)]
    let count = columns.iter().filter(|it| takes(it)).count().max(1) as f32;
    let parts: Vec<f32> = columns
        .iter()
        .map(|it| {
            if whole > 0.0 {
                weight(it) / whole
            } else if takes(it) {
                1.0 / count
            } else {
                0.0
            }
        })
        .collect();
    let more_min = wants.min - columns.iter().map(|it| it.wants.min).sum::<f32>();
    if more_min > 0.0 {
        for (column, part) in columns.iter_mut().zip(&parts) {
            column.wants.min += more_min * part;
            column.wants.max = column.wants.max.max(column.wants.min);
        }
    }
    let more_max = wants.max - columns.iter().map(Column::ideal).sum::<f32>();
    // Des colonnes toutes chiffrées gardent leurs proportions : la cellule se plie.
    if more_max > 0.0 && any_free {
        for (column, part) in columns.iter_mut().zip(&parts) {
            column.wants.max += more_max * part;
        }
    }
}

/// Une cellule, la colonne où elle commence et le nombre qu'elle en couvre.
pub(crate) struct Place {
    pub(crate) id: NodeId,
    pub(crate) column: usize,
    pub(crate) span: usize,
}

/// La place de chaque cellule, comptée ici : le moteur oublie, dans la sienne, la dernière ligne que
/// couvre un `rowspan`. `None` pour un tableau démesuré.
pub(crate) fn places(
    doc: &BaseDocument,
    cells: impl Iterator<Item = (NodeId, u16)>,
    span_cap: usize,
) -> Option<Vec<Place>> {
    let span = |id: NodeId, name| {
        doc.get_node(id)
            .and_then(|it| it.attr(name))
            .and_then(|it| it.trim().parse::<usize>().ok())
            .unwrap_or(1)
    };
    // Pour chaque colonne, la première ligne où elle est libre.
    let mut free_from: Vec<usize> = Vec::new();
    let (mut row, mut column, mut slots) = (usize::MAX, 0, 0);
    let mut found = Vec::new();
    for (id, at) in cells {
        if usize::from(at) != row {
            (row, column) = (usize::from(at), 0);
        }
        while free_from.get(column).is_some_and(|it| *it > row) {
            column += 1;
            slots += 1;
        }
        let wide = span(id, local_name!("colspan")).clamp(1, span_cap);
        let tall = match span(id, local_name!("rowspan")) {
            0 => usize::from(u16::MAX),
            it => it.min(usize::from(u16::MAX)),
        };
        slots += wide;
        if slots > SLOTS_CAP {
            return None;
        }
        let end = column + wide;
        if free_from.len() < end {
            free_from.resize(end, 0);
        }
        free_from[column..end].fill(row + tall);
        found.push(Place {
            id,
            column,
            span: wide,
        });
        column = end;
    }
    Some(found)
}

/// Ramène les `colspan`, `rowspan` et `span` à ce que le moteur sait compter. À appeler **avant** la
/// première mise en page.
///
/// Il numérote les colonnes sur seize bits et additionne sans contrôle : `colspan="65535"` suivi d'une
/// cellule arrêtait l'enfant, donc le message ne se dessinait pas. Borner chaque cellule ne suffit
/// pas : soixante-six cellules de mille colonnes débordent autant. Tout le tableau est donc compté.
/// Ce qui reste de trop, [`trim_spans`] le retire ensuite.
///
/// # Errors
///
/// Un tableau de plus de lignes ou de colonnes que le moteur n'en compte, cellules simples comprises.
pub(crate) fn bound_spans(doc: &mut BaseDocument) -> Result<(), Failure> {
    let mut changes = Vec::new();
    for id in elements(doc, |_| true) {
        if doc
            .get_node(id)
            .and_then(|it| it.element_data())
            .is_some_and(|it| part(it) == Part::Table)
        {
            bound_table(doc, id, &mut changes)?;
        }
    }
    let mut mutator = doc.mutate();
    for (id, name, value) in changes {
        mutator.set_attribute(id, attribute(name), &value.to_string());
    }
    Ok(())
}

/// Ce qu'un élément est dans le compte d'un tableau. C'est son `display` qui décide, comme pour le
/// moteur : un `<div>` peut être une cellule, et un `<table>` s'effacer dans celui qui l'entoure.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Table,
    Row,
    Cell,
    Column,
    Hidden,
    /// Un groupe, ou ce qui ne compte pas mais dont les enfants comptent.
    Through,
}

fn part(element: &blitz_dom::node::ElementData) -> Part {
    let name = &*element.name.local;
    let style = element.attr(local_name!("style")).unwrap_or_default();
    let display = declaration(style, "display");
    if display.as_deref() == Some("contents") {
        return Part::Through;
    }
    match role(element) {
        Role::Table => Part::Table,
        Role::Row => Part::Row,
        Role::Cell => Part::Cell,
        Role::Hidden => Part::Hidden,
        Role::Other if name == "col" || display.as_deref() == Some("table-column") => Part::Column,
        // Sortie de son rôle, une ligne y est remise.
        Role::Flow if name == "tr" => Part::Row,
        Role::Flow if name == "table" => Part::Table,
        Role::Other | Role::Group | Role::Flow => Part::Through,
    }
}

fn bound_table(
    doc: &BaseDocument,
    table: NodeId,
    changes: &mut Vec<(NodeId, blitz_dom::LocalName, usize)>,
) -> Result<(), Failure> {
    let number = |id: NodeId, name| {
        doc.get_node(id)
            .and_then(|it| it.attr(name))
            .and_then(|it| it.trim().parse::<usize>().ok())
    };
    let parent = |id: NodeId| doc.get_node(id).and_then(|it| it.parent);

    // Les lignes, les cellules et les `<col>`, sans entrer dans les tableaux contenus.
    let (mut rows, mut cells, mut cols) = (Vec::new(), Vec::new(), Vec::new());
    let mut stack = vec![table];
    while let Some(id) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        match node.element_data().map(part) {
            Some(Part::Cell) => cells.push((id, rows.len().saturating_sub(1))),
            Some(Part::Column) => cols.push(id),
            Some(Part::Table) if id != table => {}
            None | Some(Part::Hidden) => {}
            Some(it) => {
                if it == Part::Row {
                    rows.push(id);
                }
                stack.extend(node.children.iter().rev());
            }
        }
    }
    if rows.len() > TRACKS_CAP || cols.len() > TRACKS_CAP {
        return Err(Failure::TooComplex);
    }

    // Une cellule s'arrête à la fin de son groupe de lignes. Le moteur place l'en-tête d'abord et le
    // pied en dernier : sans dépassement, cet ordre ne change rien au compte des colonnes.
    let mut left = vec![1_usize; rows.len()];
    for at in (0..rows.len().saturating_sub(1)).rev() {
        if parent(rows[at]) == parent(rows[at + 1]) {
            left[at] = left[at + 1] + 1;
        }
    }
    for &(id, row) in &cells {
        let most = left.get(row).copied().unwrap_or(1);
        if number(id, local_name!("rowspan")).is_some_and(|it| it > most) {
            changes.push((id, local_name!("rowspan"), most));
        }
    }

    let caps = || std::iter::successors(Some(SPAN_CAP), |it| (*it > 1).then_some(it / 2));
    let width = |cap| {
        let placed = cells
            .iter()
            .map(|&(id, row)| (id, u16::try_from(row).unwrap_or(u16::MAX)));
        let places = places(doc, placed, cap)?;
        places
            .iter()
            .map(|it| it.column + it.span)
            .max()
            .or(Some(0))
    };
    let cap = caps()
        .find(|&cap| width(cap).is_some_and(|it| it <= WIDE_CAP))
        .unwrap_or(1);
    // Une colonne suppose une cellule, quand aucune n'en couvre plusieurs.
    if cap == 1 && cells.len() > TRACKS_CAP && width(1).is_none_or(|it| it > TRACKS_CAP) {
        return Err(Failure::TooComplex);
    }
    for &(id, _) in &cells {
        if let Some(wide) = number(id, local_name!("colspan")).filter(|it| !(1..=cap).contains(it))
        {
            changes.push((id, local_name!("colspan"), wide.clamp(1, cap)));
        }
    }

    let spans = |cap: usize| {
        cols.iter()
            .map(|&id| number(id, local_name!("span")).unwrap_or(1).clamp(1, cap))
            .sum::<usize>()
    };
    let cap = caps().find(|&cap| spans(cap) <= WIDE_CAP).unwrap_or(1);
    for &id in &cols {
        if number(id, local_name!("span")).is_some_and(|it| it > cap) {
            changes.push((id, local_name!("span"), cap));
        }
    }
    Ok(())
}

/// Réduit les `colspan` et les `rowspan` à ce que le tableau contient.
///
/// Le moteur crée les colonnes et les lignes annoncées, chacune avec son espacement : un
/// `colspan=100` sur deux colonnes les écartait de deux cents pixels. Un navigateur ne compte que
/// les colonnes où une cellule commence, et arrête un `rowspan` à la fin de son groupe de lignes.
pub(crate) fn trim_spans(doc: &mut BaseDocument) -> bool {
    let mut changes: Vec<(NodeId, bool, usize)> = Vec::new();
    for node in doc.tree().iter() {
        let node = node.1;
        let Some(SpecialElementData::TableRoot(context)) =
            node.element_data().map(|it| &it.special_data)
        else {
            continue;
        };
        if !context.columns.is_empty() {
            continue;
        }
        let Some(places) = places(
            doc,
            context.cells.iter().map(|it| (it.node_id, it.row)),
            SPAN_CAP,
        ) else {
            continue;
        };
        let starts: HashSet<usize> = places.iter().map(|it| it.column).collect();
        let mut starts: Vec<usize> = starts.into_iter().collect();
        starts.sort_unstable();
        let span = |id: NodeId, name| {
            doc.get_node(id)
                .and_then(|it| it.attr(name))
                .and_then(|it| it.trim().parse::<usize>().ok())
        };
        for (cell, place) in context.cells.iter().zip(&places) {
            if let Some(wide) = span(cell.node_id, local_name!("colspan")).filter(|it| *it > 1) {
                let from = starts.partition_point(|it| *it < place.column);
                let end = place.column.saturating_add(wide);
                let to = starts.partition_point(|it| *it < end);
                let kept = (to - from).max(1);
                if kept < wide {
                    changes.push((cell.node_id, true, kept));
                }
            }
            if let Some(tall) = span(cell.node_id, local_name!("rowspan")).filter(|it| *it != 1) {
                let row = usize::from(cell.row);
                let group = context.rows.get(row).and_then(|it| it.group);
                let rest = context.rows.iter().skip(row);
                let left = rest.take_while(|it| it.group == group).count().max(1);
                if tall == 0 || tall > left {
                    changes.push((cell.node_id, false, left));
                }
            }
        }
    }
    let changed = !changes.is_empty();
    let mut mutator = doc.mutate();
    for (id, wide, value) in changes {
        let name = if wide {
            local_name!("colspan")
        } else {
            local_name!("rowspan")
        };
        mutator.set_attribute(id, attribute(name), &value.to_string());
    }
    changed
}
