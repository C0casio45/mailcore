//! Compare deux relevés de `mesurer`, ou celui d'un navigateur et le nôtre, comme un lecteur le
//! ferait : ce qui ne se lit plus d'abord, ce qui est décalé ensuite.
//!
//! ```text
//! comparer <référence> <vue> <sortie> [images] [bord=8] [intervalle=10] [bloc=8] [page=8] [coupures=15]
//! ```
//!
//! Chaque dossier contient `X.tsv` et `X.png`. La sortie : `mails.tsv`, une ligne de mesures par
//! mail ; `familles.tsv`, leur résumé ; `detail/X.txt`, chaque écart et sa place ; et, avec `images`,
//! `paires/X.png`, les deux dessins côte à côte.
//!
//! Les positions seules sont comparées, jamais les pixels du texte : le lissage diffère d'un moteur à
//! l'autre. L'image ne sert qu'à savoir si un mot se **voit** — un mot recouvert, coupé ou de la
//! couleur de son fond a une place et ne se lit pas.

#![allow(clippy::unwrap_used, clippy::expect_used)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use image::RgbaImage;

#[derive(Debug, Clone, Copy)]
struct Area {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Area {
    fn right(self) -> f64 {
        self.x + self.w
    }
    fn bottom(self) -> f64 {
        self.y + self.h
    }
    /// La part de la plus petite des deux surfaces que l'autre recouvre.
    fn overlap(self, other: Self) -> f64 {
        let w = self.right().min(other.right()) - self.x.max(other.x);
        let h = self.bottom().min(other.bottom()) - self.y.max(other.y);
        if w <= 0.0 || h <= 0.0 {
            return 0.0;
        }
        w * h / (self.w * self.h).min(other.w * other.h).max(0.01)
    }
    /// Vrai si les deux sont sur la même ligne.
    fn level(self, other: Self) -> bool {
        let h = self.bottom().min(other.bottom()) - self.y.max(other.y);
        h > 0.5 * self.h.min(other.h)
    }
    fn around(self, other: Self) -> bool {
        let (x, y) = (other.x + other.w / 2.0, other.y + other.h / 2.0);
        self.x <= x && x <= self.right() && self.y <= y && y <= self.bottom()
    }
}

struct Word {
    text: String,
    area: Area,
    size: f64,
    look: Look,
}

/// Ce que l'image montre à la place d'un mot : la couleur la plus répandue, et le plus grand écart
/// d'un nombre notable de points à cette couleur.
#[derive(Clone, Copy, Default)]
struct Look {
    ground: [u8; 3],
    contrast: u8,
    /// Faux si le mot est hors de l'image : on ne sait pas.
    seen: bool,
}

struct Block {
    tag: String,
    color: [u8; 3],
    area: Area,
}

struct Side {
    words: Vec<Word>,
    links: Vec<(String, Area)>,
    images: Vec<Area>,
    blocks: Vec<Block>,
    width: f64,
    height: f64,
    picture: RgbaImage,
}

fn far(a: [u8; 3], b: [u8; 3]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.abs_diff(b))
        .max()
        .unwrap_or_default()
}

fn look(picture: &RgbaImage, at: Area) -> Look {
    let (x0, y0) = (at.x.max(0.0).floor() as u32, at.y.max(0.0).floor() as u32);
    let (x1, y1) = (
        (at.right().ceil().max(0.0) as u32).min(picture.width()),
        (at.bottom().ceil().max(0.0) as u32).min(picture.height()),
    );
    if x1 <= x0 || y1 <= y0 {
        return Look::default();
    }
    let mut counts: HashMap<[u8; 3], u32> = HashMap::new();
    for y in y0..y1 {
        for x in x0..x1 {
            let p = picture.get_pixel(x, y).0;
            *counts.entry([p[0], p[1], p[2]]).or_default() += 1;
        }
    }
    let ground = *counts.iter().max_by_key(|it| (it.1, it.0)).unwrap().0;
    let mut steps: Vec<(u8, u32)> = counts.iter().map(|(&c, &n)| (far(c, ground), n)).collect();
    steps.sort_unstable_by(|a, b| b.cmp(a));
    let wanted = ((x1 - x0) * (y1 - y0) / 100).max(2);
    let (mut sum, mut contrast) = (0, 0);
    for (step, n) in steps {
        sum += n;
        contrast = step;
        if sum >= wanted {
            break;
        }
    }
    Look {
        ground,
        contrast,
        seen: true,
    }
}

fn rgb(text: &str) -> Option<[u8; 3]> {
    let inner = text.split_once('(')?.1.split_once(')')?.0;
    let mut parts = inner.split(',').map(|it| it.trim().parse::<f64>());
    let mut next = || parts.next()?.ok().map(|it| it as u8);
    Some([next()?, next()?, next()?])
}

fn read(folder: &Path, name: &str) -> Option<Side> {
    let text = std::fs::read_to_string(folder.join(format!("{name}.tsv"))).ok()?;
    let picture = image::open(folder.join(format!("{name}.png")))
        .ok()?
        .to_rgba8();
    let mut side = Side {
        words: Vec::new(),
        links: Vec::new(),
        images: Vec::new(),
        blocks: Vec::new(),
        width: 0.0,
        height: 0.0,
        picture,
    };
    for line in text.lines() {
        let mut parts = line.splitn(6, '\t');
        let kind = parts.next()?;
        let mut number = || {
            parts
                .next()
                .and_then(|it| it.parse::<f64>().ok())
                .unwrap_or_default()
        };
        let area = Area {
            x: number(),
            y: number(),
            w: number(),
            h: number(),
        };
        let detail = parts.next().unwrap_or_default();
        match kind {
            "page" => (side.width, side.height) = (area.w, area.h),
            "mot" => {
                let mut it = detail.splitn(3, ' ');
                let (text, size) = (it.next()?, it.next().unwrap_or_default());
                side.words.push(Word {
                    text: text.to_owned(),
                    area,
                    size: size.trim_end_matches("px").parse().unwrap_or(16.0),
                    look: look(&side.picture, area),
                });
            }
            "lien" => side.links.push((detail.to_owned(), area)),
            "image" => side.images.push(area),
            "bloc" => {
                let (tag, rest) = detail.split_once(' ').unwrap_or((detail, ""));
                // Une rangée n'a pas de boîte chez nous ; son fond se lit derrière les mots.
                if let (Some(color), false) = (
                    rgb(rest),
                    matches!(tag, "tr" | "tbody" | "thead" | "tfoot" | "html" | "body"),
                ) {
                    side.blocks.push(Block {
                        tag: tag.to_owned(),
                        color,
                        area,
                    });
                }
            }
            _ => {}
        }
    }
    Some(side)
}

/// Les caractères qui se voient, sans la casse : l'un des relevés précède `text-transform`, l'autre
/// le suit.
fn letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().flat_map(char::to_lowercase).filter(|&c| {
        !c.is_control()
            && !matches!(c, '\u{ad}' | '\u{34f}' | '\u{feff}' | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{fe00}'..='\u{fe0f}')
    })
}

/// La plus longue suite commune, en paires d'indices.
fn common<T: PartialEq>(a: &[T], b: &[T]) -> Vec<(usize, usize)> {
    let head = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let (ra, rb) = (&a[head..], &b[head..]);
    let tail = ra
        .iter()
        .rev()
        .zip(rb.iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (ma, mb) = (&ra[..ra.len() - tail], &rb[..rb.len() - tail]);
    let wide = mb.len() + 1;
    let mut best = vec![0_u32; (ma.len() + 1) * wide];
    for i in (0..ma.len()).rev() {
        for j in (0..mb.len()).rev() {
            best[i * wide + j] = if ma[i] == mb[j] {
                best[(i + 1) * wide + j + 1] + 1
            } else {
                best[(i + 1) * wide + j].max(best[i * wide + j + 1])
            };
        }
    }
    let mut pairs: Vec<_> = (0..head).map(|i| (i, i)).collect();
    let (mut i, mut j) = (0, 0);
    while i < ma.len() && j < mb.len() {
        if ma[i] == mb[j] {
            pairs.push((head + i, head + j));
            (i, j) = (i + 1, j + 1);
        } else if best[(i + 1) * wide + j] >= best[i * wide + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs.extend((0..tail).map(|k| (a.len() - tail + k, b.len() - tail + k)));
    pairs
}

/// Pour chaque mot de la référence, celui de la vue ; et les mots de la vue que rien ne réclame.
fn pair_words(reference: &[Word], view: &[Word]) -> (Vec<Option<usize>>, Vec<usize>) {
    // Lettre à lettre : les deux relevés ne coupent pas les mots aux mêmes endroits.
    let spell = |words: &[Word]| -> (Vec<char>, Vec<usize>) {
        words
            .iter()
            .enumerate()
            .flat_map(|(at, word)| {
                letters(&word.text)
                    .map(move |c| (c, at))
                    .collect::<Vec<_>>()
            })
            .unzip()
    };
    let ((ra, rw), (va, vw)) = (spell(reference), spell(view));
    let mut hits: Vec<Vec<usize>> = vec![Vec::new(); reference.len()];
    let mut used: Vec<usize> = vec![0; view.len()];
    for (i, j) in common(&ra, &va) {
        hits[rw[i]].push(vw[j]);
        used[vw[j]] += 1;
    }
    let mut found: Vec<Option<usize>> = reference
        .iter()
        .zip(&hits)
        .map(|(word, hits)| {
            let long = letters(&word.text).count();
            let (first, last) = (hits.first()?, hits.last()?);
            // Des lettres éparses ne font pas un mot.
            (hits.len() * 10 >= long * 6 && last - first <= 3).then_some(*first)
        })
        .collect();
    let mut left: Vec<usize> = (0..view.len())
        .filter(|&at| {
            let long = letters(&view[at].text).count();
            long > 0 && used[at] * 10 < long * 6
        })
        .collect();
    // Ce qui est dessiné ailleurs dans l'ordre n'est pas perdu.
    for (at, word) in reference.iter().enumerate() {
        if found[at].is_none()
            && let Some(k) = left
                .iter()
                .position(|&it| letters(&view[it].text).eq(letters(&word.text)))
        {
            found[at] = Some(left.remove(k));
        }
    }
    (found, left)
}

/// Les suites de mots posés côte à côte sur une ligne : `(premier, dernier)`.
fn runs(words: &[Word]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for at in 0..words.len() {
        if let Some(last) = out.last_mut() {
            let (a, b) = (&words[last.1], &words[at]);
            let gap = (b.area.x - a.area.right()).max(a.area.x - b.area.right());
            if a.area.level(b.area) && gap.abs() < 1.2 * a.size.max(b.size) {
                last.1 = at;
                continue;
            }
        }
        out.push((at, at));
    }
    out
}

fn hull(words: &[Word]) -> Area {
    let left = words.iter().map(|it| it.area.x).fold(f64::MAX, f64::min);
    let right = words
        .iter()
        .map(|it| it.area.right())
        .fold(f64::MIN, f64::max);
    Area {
        x: left,
        w: right - left,
        ..words[0].area
    }
}

/// Les mesures d'un mail, dans l'ordre des colonnes.
#[derive(Default)]
struct Marks {
    lost: usize,
    unreadable: usize,
    overlapped: usize,
    dead_links: usize,
    buttons: usize,
    grounds: usize,
    revealed: usize,
    stacked: usize,
    overflow: f64,
    edge: f64,
    edges: usize,
    gap: f64,
    gaps: usize,
    block: f64,
    blocks: usize,
    images: usize,
    page: f64,
    breaks: f64,
    words: usize,
}

struct Limits {
    edge: f64,
    gap: f64,
    block: f64,
    page: f64,
    breaks: f64,
}

/// À partir de quel contraste un mot de la référence compte comme lisible, et en dessous duquel il ne
/// l'est plus chez nous.
const READABLE: u8 = 60;
const FAINT: u8 = 30;

fn compare(reference: &Side, view: &Side, limits: &Limits, notes: &mut String) -> Marks {
    let mut marks = Marks {
        words: reference.words.len(),
        ..Marks::default()
    };
    let (found, extra) = pair_words(&reference.words, &view.words);
    let place = |it: Area| format!("{:.0},{:.0} {:.0}x{:.0}", it.x, it.y, it.w, it.h);
    let mut shift = 0.0;
    for (word, at) in reference.words.iter().zip(&found) {
        if word.look.seen && word.look.contrast < FAINT || letters(&word.text).next().is_none() {
            continue;
        }
        let Some(ours) = at.map(|at| &view.words[at]) else {
            marks.lost += 1;
            let _ = writeln!(notes, "PERDU {} en {}", word.text, place(word.area));
            continue;
        };
        shift = ours.area.y - word.area.y;
        let outside = !ours.look.seen;
        // Un point seul a trop peu de pixels pour juger de son contraste.
        let judged = word.text.chars().any(char::is_alphanumeric);
        if outside || judged && ours.look.contrast < FAINT && word.look.contrast >= READABLE {
            marks.unreadable += 1;
            let _ = writeln!(notes, "ILLISIBLE {} en {}", word.text, place(ours.area));
        } else if word.look.seen && far(word.look.ground, ours.look.ground) > 24 {
            let button = reference.links.iter().any(|it| it.1.around(word.area));
            marks.grounds += 1;
            marks.buttons += usize::from(button);
            let _ = writeln!(
                notes,
                "FOND{} {} en {} : {:?} au lieu de {:?}",
                if button { " (lien)" } else { "" },
                word.text,
                place(ours.area),
                ours.look.ground,
                word.look.ground
            );
        }
    }
    for at in extra {
        let word = &view.words[at];
        if word.look.seen && word.look.contrast >= FAINT {
            marks.revealed += 1;
            let _ = writeln!(notes, "EN TROP {} en {}", word.text, place(word.area));
        }
    }

    // Deux mots l'un sur l'autre, quand la référence les sépare.
    let kept: Vec<(usize, usize)> = found
        .iter()
        .enumerate()
        .filter_map(|(at, it)| Some((at, (*it)?)))
        .collect();
    let moved = |r: usize, v: usize| {
        let (a, b) = (reference.words[r].area, view.words[v].area);
        (a.x - b.x).abs() > 3.0 || (a.y - b.y).abs() > 3.0
    };
    for (k, &(ra, va)) in kept.iter().enumerate() {
        for &(rb, vb) in &kept[k + 1..] {
            if va != vb
                && view.words[va].area.overlap(view.words[vb].area) > 0.25
                && reference.words[ra].area.overlap(reference.words[rb].area) < 0.1
                && view.words[va].look.contrast >= FAINT
                && (moved(ra, va) || moved(rb, vb))
            {
                marks.overlapped += 1;
                let _ = writeln!(
                    notes,
                    "SUPERPOSÉ {} et {} en {}",
                    view.words[va].text,
                    view.words[vb].text,
                    place(view.words[vb].area)
                );
            }
        }
    }

    let ours: HashSet<&str> = view.links.iter().map(|it| it.0.as_str()).collect();
    let theirs: HashSet<&str> = reference.links.iter().map(|it| it.0.as_str()).collect();
    for url in &theirs {
        if !ours.contains(url) {
            marks.dead_links += 1;
            let _ = writeln!(notes, "LIEN ABSENT {url}");
        }
    }

    // Lignes : le bord, l'intervalle, les colonnes.
    let (lines, our_lines) = (runs(&reference.words), runs(&view.words));
    let line_of: HashMap<usize, usize> = our_lines
        .iter()
        .enumerate()
        .flat_map(|(at, it)| (it.0..=it.1).map(move |word| (word, at)))
        .collect();
    let mut before: Option<(Area, Area)> = None;
    for &(first, last) in &lines {
        let Some(at) = found[first] else {
            before = None;
            continue;
        };
        let (from, to) = our_lines[line_of[&at]];
        let a = hull(&reference.words[first..=last]);
        let b = hull(&view.words[from..=to]);
        let shifts = [
            b.x - a.x,
            b.x + b.w / 2.0 - a.x - a.w / 2.0,
            b.right() - a.right(),
        ];
        let off = shifts
            .into_iter()
            .min_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap();
        marks.edge = marks.edge.max(off.abs());
        if off.abs() > limits.edge {
            marks.edges += 1;
            let _ = writeln!(
                notes,
                "BORD {off:+.0} ligne « {} » en {}",
                reference.words[first].text,
                place(a)
            );
        }
        // Une ligne qui commence ailleurs chez nous vient d'une coupure, comptée à part.
        if from != at {
            before = None;
            continue;
        }
        let (a, b) = (reference.words[first].area, view.words[at].area);
        if let Some((pa, pb)) = before {
            let beside = pa.level(a) || (a.y - pa.y).abs() < 4.0;
            if beside && !pb.level(b) && b.y >= pb.bottom() - 1.0 {
                marks.stacked += 1;
                let _ = writeln!(
                    notes,
                    "EMPILÉ {} en {}",
                    reference.words[first].text,
                    place(b)
                );
            } else {
                let off = (b.bottom() - pb.bottom()) - (a.bottom() - pa.bottom());
                marks.gap = marks.gap.max(off.abs());
                if off.abs() > limits.gap {
                    marks.gaps += 1;
                    let _ = writeln!(
                        notes,
                        "INTERVALLE {off:+.0} avant « {} » en {}",
                        reference.words[first].text,
                        place(a)
                    );
                }
            }
        }
        before = Some((a, b));
    }
    let (mut pairs, mut moved) = (0, 0);
    for (at, both) in found.windows(2).enumerate() {
        if let [Some(a), Some(b)] = *both
            && a != b
        {
            pairs += 1;
            let theirs = reference.words[at].area.level(reference.words[at + 1].area);
            moved += usize::from(theirs != view.words[a].area.level(view.words[b].area));
        }
    }
    marks.breaks = 100.0 * moved as f64 / f64::from(pairs.max(1));

    // Blocs : par couleur, dans l'ordre du document.
    let near = |it: &Block| (it.tag.clone(), it.color);
    let (a, b): (Vec<_>, Vec<_>) = (
        reference.blocks.iter().map(near).collect(),
        view.blocks.iter().map(near).collect(),
    );
    let matched = common(&a, &b);
    for &(i, j) in &matched {
        let (a, b) = (reference.blocks[i].area, view.blocks[j].area);
        let off = [b.x - a.x, b.right() - a.right(), b.h - a.h]
            .into_iter()
            .max_by(|a, b| a.abs().total_cmp(&b.abs()))
            .unwrap();
        marks.block = marks.block.max(off.abs());
        if off.abs() > limits.block {
            marks.blocks += 1;
            let _ = writeln!(
                notes,
                "BLOC {} {:?} : {} au lieu de {}",
                reference.blocks[i].tag,
                reference.blocks[i].color,
                place(b),
                place(a)
            );
        }
    }
    let known: HashSet<usize> = matched.iter().map(|it| it.0).collect();
    for (at, block) in reference.blocks.iter().enumerate() {
        if !known.contains(&at) && block.area.w > 2.0 && block.area.h > 2.0 {
            marks.blocks += 1;
            marks.block = marks.block.max(100.0);
            let _ = writeln!(
                notes,
                "BLOC ABSENT {} {:?} en {}",
                block.tag,
                block.color,
                place(block.area)
            );
        }
    }

    for (a, b) in reference.images.iter().zip(&view.images) {
        if (a.w - b.w).abs() > 4.0 || (a.h - b.h).abs() > 4.0 {
            marks.images += 1;
            let _ = writeln!(notes, "IMAGE {} au lieu de {}", place(*b), place(*a));
        }
    }
    if reference.images.len() != view.images.len() {
        marks.images += 1;
        let _ = writeln!(
            notes,
            "IMAGES : {} au lieu de {}",
            view.images.len(),
            reference.images.len()
        );
    }
    marks.overflow = (view.width - reference.width.max(800.0)).max(0.0);
    marks.page = 100.0 * shift / reference.height.max(1.0);
    let _ = writeln!(
        notes,
        "PAGE {:.0}x{:.0} au lieu de {:.0}x{:.0}, dernier mot décalé de {shift:+.0}",
        view.width, view.height, reference.width, reference.height
    );
    marks
}

impl Marks {
    fn grave(&self) -> bool {
        self.lost + self.unreadable + self.overlapped + self.dead_links > 0 || self.overflow > 40.0
    }

    fn visible(&self, limits: &Limits) -> bool {
        self.grave()
            || self.grounds + self.revealed + self.stacked + self.edges + self.gaps + self.blocks
                > 0
            || self.images > 0
            || self.overflow > 8.0
            || self.page.abs() > limits.page
            || self.breaks > limits.breaks
    }

    /// La gêne du lecteur : ce qui ne se lit pas pèse plus que tout ce qui est décalé.
    fn trouble(&self) -> f64 {
        let many = |n: usize, weight: f64| weight * (n.min(20) as f64);
        1000.0 * f64::from(u8::from(self.grave()))
            + many(self.lost, 100.0)
            + many(self.unreadable, 100.0)
            + many(self.overlapped, 60.0)
            + many(self.dead_links, 60.0)
            + many(self.buttons, 40.0)
            + many(self.grounds, 20.0)
            + many(self.stacked, 30.0)
            + many(self.revealed, 10.0)
            + self.overflow.min(400.0)
            + many(self.edges, 5.0)
            + many(self.gaps, 3.0)
            + many(self.blocks, 5.0)
            + many(self.images, 3.0)
            + self.page.abs().min(100.0)
            + self.breaks
    }

    const HEAD: &'static str = "perdus\tillisibles\tsuperposes\tliens\tboutons\tfonds\ten_trop\tempiles\tdeborde\tbord\tbords\tinterv\tintervs\tbloc\tblocs\timages\tpage%\tcoupures%\tmots";

    fn row(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.0}\t{:.1}\t{}\t{:.1}\t{}\t{:.1}\t{}\t{}\t{:.1}\t{:.1}\t{}",
            self.lost,
            self.unreadable,
            self.overlapped,
            self.dead_links,
            self.buttons,
            self.grounds,
            self.revealed,
            self.stacked,
            self.overflow,
            self.edge,
            self.edges,
            self.gap,
            self.gaps,
            self.block,
            self.blocks,
            self.images,
            self.page,
            self.breaks,
            self.words
        )
    }
}

/// Les deux dessins côte à côte, un trait entre eux.
fn beside(a: &RgbaImage, b: &RgbaImage) -> RgbaImage {
    let mut out = RgbaImage::from_pixel(
        a.width() + 12 + b.width(),
        a.height().max(b.height()).min(2400),
        image::Rgba([255, 0, 200, 255]),
    );
    image::imageops::replace(&mut out, a, 0, 0);
    image::imageops::replace(&mut out, b, i64::from(a.width()) + 12, 0);
    out
}

fn main() {
    let mut limits = Limits {
        edge: 8.0,
        gap: 10.0,
        block: 8.0,
        page: 8.0,
        breaks: 15.0,
    };
    let (mut paths, mut pictures) = (Vec::new(), false);
    for argument in std::env::args().skip(1) {
        let value = |it: &str| it.parse::<f64>().expect("seuil");
        match argument.split_once('=') {
            Some(("bord", it)) => limits.edge = value(it),
            Some(("intervalle", it)) => limits.gap = value(it),
            Some(("bloc", it)) => limits.block = value(it),
            Some(("page", it)) => limits.page = value(it),
            Some(("coupures", it)) => limits.breaks = value(it),
            Some(_) => panic!("argument inconnu : {argument}"),
            None if argument == "images" => pictures = true,
            None => paths.push(PathBuf::from(argument)),
        }
    }
    let [reference, view, output] = paths.as_slice() else {
        panic!("référence, vue, sortie");
    };
    for folder in ["detail", "paires"] {
        std::fs::create_dir_all(output.join(folder)).expect("dossier de sortie");
    }
    let mut names: Vec<String> = std::fs::read_dir(reference)
        .expect("référence lisible")
        .filter_map(|it| {
            let path = it.ok()?.path();
            (path.extension()? == "tsv").then(|| path.file_stem()?.to_str().map(str::to_owned))?
        })
        .filter(|it| !it.starts_with('_'))
        .collect();
    names.sort();
    let mut rows = Vec::new();
    for name in names {
        let Some(theirs) = read(reference, &name) else {
            println!("{name} : référence incomplète");
            continue;
        };
        let Some(ours) = read(view, &name) else {
            println!("{name} : pas de vue");
            continue;
        };
        let mut notes = String::new();
        let marks = compare(&theirs, &ours, &limits, &mut notes);
        std::fs::write(output.join("detail").join(format!("{name}.txt")), notes).unwrap();
        if pictures {
            beside(&theirs.picture, &ours.picture)
                .save(output.join("paires").join(format!("{name}.png")))
                .unwrap();
        }
        rows.push((name, marks));
    }

    let mut families: BTreeMap<String, Vec<&Marks>> = BTreeMap::new();
    for (name, marks) in &rows {
        let family = name.split('-').nth(1).unwrap_or_default().to_owned();
        families.entry(family).or_default().push(marks);
    }
    let mut table = String::from(
        "famille\tmails\tfideles\tgraves\tperdus\tillisibles\tsuperposes\tliens\tboutons\tfonds\tempiles\tblocs\tbords\tintervs\tgene\n",
    );
    let mut summary: Vec<(String, Vec<&Marks>)> = families.into_iter().collect();
    let trouble = |all: &[&Marks]| all.iter().map(|it| it.trouble()).sum::<f64>();
    summary.sort_by(|a, b| trouble(&b.1).total_cmp(&trouble(&a.1)));
    summary.push(("TOTAL".to_owned(), rows.iter().map(|it| &it.1).collect()));
    for (family, all) in &summary {
        let sum = |of: fn(&Marks) -> usize| all.iter().map(|it| of(it)).sum::<usize>();
        let _ = writeln!(
            table,
            "{family}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:.0}",
            all.len(),
            all.iter().filter(|it| !it.visible(&limits)).count(),
            all.iter().filter(|it| it.grave()).count(),
            sum(|it| it.lost),
            sum(|it| it.unreadable),
            sum(|it| it.overlapped),
            sum(|it| it.dead_links),
            sum(|it| it.buttons),
            sum(|it| it.grounds),
            sum(|it| it.stacked),
            sum(|it| it.blocks),
            sum(|it| it.edges),
            sum(|it| it.gaps),
            trouble(all)
        );
    }
    std::fs::write(output.join("familles.tsv"), &table).unwrap();
    rows.sort_by(|a, b| b.1.trouble().total_cmp(&a.1.trouble()));
    let mut lines = format!("nom\tverdict\tgene\t{}\n", Marks::HEAD);
    for (name, marks) in &rows {
        let verdict = if marks.grave() {
            "grave"
        } else if marks.visible(&limits) {
            "visible"
        } else {
            "fidele"
        };
        let _ = writeln!(
            lines,
            "{name}\t{verdict}\t{:.0}\t{}",
            marks.trouble(),
            marks.row()
        );
    }
    std::fs::write(output.join("mails.tsv"), lines).unwrap();
    print!("{table}");
}
