//! Le texte qu'un corps HTML **montre**, pour le citer, le transférer ou le donner à lire.
//!
//! Un message peut porter deux textes : celui que l'écran dessine, et un autre — une partie
//! `text/plain` différente, un paragraphe à `display:none`. Citer le second fait partir chez
//! quelqu'un une phrase que l'utilisateur n'a jamais vue, et la donner à un modèle lui fait lire des
//! consignes que personne n'a lues avant lui. L'écran fait foi : [`read`] part du HTML **assaini**,
//! celui qui se dessine, et en retire ce qui ne se voit pas.
//!
//! ## Dans le doute, un texte est visible
//!
//! Ce n'est pas un moteur de style, et il ne le devient pas. Perdre une phrase que l'écran montre est
//! pire que citer un texte caché d'une façon rare : un calcul CSS est tenu pour visible, une
//! déclaration que le moteur refuserait est ignorée, et un retrait ne cache que s'il est démesuré.
//!
//! Est tenu pour caché : `display:none`, une opacité presque nulle, une police de moins de quatre
//! pixels — les seuils de `mailview` —, et une ligne poussée loin hors de la page. La taille s'hérite
//! **et se redéfinit** : un gabarit courant met `font-size:0` sur une cellule et une vraie taille sur
//! ce qu'elle contient.
//!
//! Deux absents, parce que l'écran les montre : `visibility`, que la liste blanche de
//! [`crate::sanitize`] retire, et la couleur — `mailview` redonne une encre lisible au texte
//! confondu avec son fond.
//!
//! `mailview` vérifie au pixel que les deux disent la même chose des mêmes cas
//! (`engine/tests/visible.rs`) ; ce qui diverge encore y est relevé, et dit dans `docs/PRIVACY.md`.
//!
//! **Ni l'index plein texte ni les vecteurs ne passent par ici** : ils prennent tous les mots.

use std::sync::Arc;

use crate::blocks::{Block, Kind, MAX_BLOCKS, Tag, blocks, raw_attribute};

/// Ce qu'un corps montre.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    /// Le texte, l'adresse de chaque lien écrite après lui : `Suivre le colis <https://…>`. Pour qui
    /// n'aura pas le HTML — le destinataire d'un transfert, un modèle.
    pub text: String,
    /// Le même sans ces adresses, pour une citation. `None` : aucune n'a été ajoutée.
    pub quote: Option<String>,
    /// Vrai si la fin manque : le message a plus de lignes qu'on n'en montre.
    pub cut: bool,
}

/// Lit le texte visible d'un HTML **assaini**, une ligne par ligne affichée.
///
/// Les citations sont préfixées de `> `, comme dans un courrier en texte brut, et le texte de
/// remplacement d'une image est à la place de l'image.
#[must_use]
pub fn read(html: &str) -> Shown {
    let blocks = blocks(&without_hidden(html));
    let (text, added) = lines(&blocks, true);
    Shown {
        text,
        quote: added.then(|| lines(&blocks, false).0),
        cut: blocks.len() > MAX_BLOCKS,
    }
}

/// Le texte visible, sans les adresses des liens.
#[must_use]
pub fn text(html: &str) -> String {
    lines(&blocks(&without_hidden(html)), false).0
}

/// Vrai si ce HTML assaini n'est que du texte : des paragraphes et des citations, sans un attribut.
///
/// Le lecteur le dessine alors lui-même, et montre la partie texte du message s'il n'y a rien dedans.
/// Tout autre HTML a une mise en page, même vide : c'est elle qu'on voit.
#[must_use]
pub fn is_plain(html: &str) -> bool {
    const PLAIN: &[&str] = &["p", "br", "div", "blockquote", "b", "strong", "i", "em"];
    // L'assainisseur échappe tout `<` du texte : ceux qui restent ouvrent une balise.
    html.split('<').skip(1).all(|tag| {
        let name = tag.split('>').next().unwrap_or(tag);
        PLAIN.contains(&name.trim_matches(['/', ' ']))
    })
}

/// Le texte des blocs, et vrai si une adresse y a été ajoutée.
fn lines(blocks: &[Block], links: bool) -> (String, bool) {
    let mut out = String::new();
    let mut before = 0;
    let mut link = Link::default();
    for block in blocks {
        if block.runs.iter().all(|it| it.text.trim().is_empty()) {
            continue;
        }
        let first = block.runs.first().and_then(|it| it.style.link.as_ref());
        if links {
            link.follow(first, &mut out);
        }
        let depth = usize::from(block.quote);
        if !out.is_empty() {
            out.push('\n');
            if !block.tight {
                // Une ligne vide entre deux paragraphes cités reste dans la citation.
                out.push_str("> ".repeat(depth.min(before)).trim_end());
                out.push('\n');
            }
        }
        before = depth;
        out.push_str(&"> ".repeat(depth));
        if let Kind::Item { depth, .. } = block.kind {
            out.push_str(&"  ".repeat(usize::from(depth.saturating_sub(1))));
        }
        match &block.marker {
            Some(marker) => {
                out.push_str(marker);
                out.push(' ');
            }
            None if matches!(block.kind, Kind::Item { .. }) => out.push_str("  "),
            None => {}
        }
        for run in &block.runs {
            if links {
                link.follow(run.style.link.as_ref(), &mut out);
                link.said.push_str(&run.text);
            }
            out.push_str(&run.text);
        }
        out.truncate(out.trim_end().len());
    }
    link.follow(None, &mut out);
    (out, link.added)
}

/// Le lien en cours d'écriture. Un même lien peut couvrir plusieurs fragments et plusieurs lignes : son
/// adresse ne s'écrit qu'après le dernier.
#[derive(Debug, Default)]
struct Link {
    open: Option<Arc<str>>,
    /// Ce qui se lit dedans.
    said: String,
    added: bool,
}

/// L'adresse la plus longue écrite. Au-delà, c'est dit.
const LONGEST_LINK: usize = 2_000;

impl Link {
    /// Passe au lien du fragment suivant, et écrit l'adresse de celui qui finit.
    fn follow(&mut self, next: Option<&Arc<str>>, out: &mut String) {
        if self.open.as_ref() == next {
            return;
        }
        let said = std::mem::take(&mut self.said);
        let Some(url) = std::mem::replace(&mut self.open, next.cloned()) else {
            return;
        };
        let url = url.trim();
        let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        let leads = ["http://", "https://", "mailto:", "tel:"];
        if !leads.iter().any(|it| lower.starts_with(it)) || same_address(&said, url) {
            return;
        }
        let end = out.trim_end().len();
        let spaced = out.len() > end;
        out.truncate(end);
        if url.len() > LONGEST_LINK {
            out.push_str(" <adresse trop longue pour être reprise>");
        } else {
            out.push_str(" <");
            for c in url.chars() {
                // Une adresse n'a ni blanc ni chevron : ils couperaient celle qu'on écrit.
                if c.is_whitespace() || c.is_control() || matches!(c, '<' | '>') {
                    let mut bytes = [0; 4];
                    for byte in c.encode_utf8(&mut bytes).bytes() {
                        out.push_str(&format!("%{byte:02X}"));
                    }
                } else {
                    out.push(c);
                }
            }
            out.push('>');
        }
        if spaced {
            out.push(' ');
        }
        self.added = true;
    }
}

/// Vrai si le texte du lien donne déjà son adresse : entière, ou seule et sans son `https://`.
///
/// Une adresse qui en **contient** une autre ne la donne pas : c'est la ruse ordinaire.
fn same_address(said: &str, url: &str) -> bool {
    let bare = |it: &str| {
        let it = it.trim().to_lowercase();
        let it = ["https://", "http://", "mailto:", "tel:"]
            .iter()
            .find_map(|lead| it.strip_prefix(lead))
            .unwrap_or(&it);
        it.trim_end_matches('/').to_owned()
    };
    said.split_whitespace().any(|it| it == url) || bare(said) == bare(url)
}

/// Le même HTML, sans les textes qui ne se voient pas, et chaque image remplacée par le texte que
/// l'écran montre à sa place.
///
/// L'entrée sort de l'assainisseur : ses balises sont équilibrées, une pile suffit donc à savoir de
/// quoi chaque texte hérite. Un document coupé la laisse pleine, ce qui ne change rien.
fn without_hidden(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut stack: Vec<Look> = Vec::new();
    let mut look = Look::PAGE;
    // Ce qui est hors de la page au début de la ligne en cours. Un retrait ne déplace que la première
    // ligne d'un bloc : passé cette largeur, un `<br>` ou un autre bloc, le texte se voit.
    let mut away: Option<f32> = None;
    let mut index = 0;
    while index < html.len() {
        // Un texte commence où finit une balise, ou au début : jamais au milieu d'un caractère.
        let opens = html.as_bytes()[index] == b'<';
        let tag = if opens { Tag::at(html, index) } else { None };
        let end = tag.as_ref().map_or_else(
            || {
                let from = index + usize::from(opens);
                html[from..].find('<').map_or(html.len(), |at| from + at)
            },
            |it| it.end.max(index + 1),
        );
        let piece = &html[index..end];
        index = end;
        let Some(tag) = tag else {
            if look.is_seen() {
                out.push_str(back_on_page(piece, look.size, &mut away));
            }
            continue;
        };
        if tag.closing {
            if !look.gone {
                out.push_str(piece);
            }
            if look.block {
                away = None;
            }
            look = stack.pop().unwrap_or(Look::PAGE);
            continue;
        }
        let attributes = tag.attributes(html);
        let inner = look.of(tag.name, attributes);
        if tag.name == "img" {
            // Le cadre a sa propre taille de police : celle d'ici ne le cache pas.
            if !inner.gone && inner.is_on_page() && away.is_none() {
                out.push_str(&caption(attributes));
            }
            continue;
        }
        if !inner.gone {
            out.push_str(piece);
        }
        if matches!(tag.name, "br" | "hr") {
            away = None;
        }
        if !matches!(tag.name, "" | "br" | "hr" | "col" | "wbr") {
            stack.push(look);
            look = inner;
            if look.block {
                let start = look.left + look.indent;
                away = (!PAGE.contains(&start)).then_some((-start).max(0.0));
            }
        }
    }
    out
}

/// Ce qui de ce texte revient dans la page, quand sa ligne commence `away` pixels à gauche.
///
/// Les lettres sont comptées larges : le doute rend un mot de trop, jamais un mot de moins. Poussée à
/// droite, une ligne ne garde que son premier mot : le suivant passe à la ligne, qui se voit.
fn back_on_page<'a>(text: &'a str, size: f32, away: &mut Option<f32>) -> &'a str {
    let Some(left) = away else {
        return text;
    };
    let mut started = false;
    for (at, c) in text.char_indices() {
        if c.is_ascii_whitespace() {
            if started && *left <= 0.0 {
                *away = None;
                return &text[at..];
            }
            *left -= size * 0.3;
            continue;
        }
        started = true;
        let wide = !c.is_ascii() || c.is_ascii_uppercase() || matches!(c, 'm' | 'w');
        *left -= size * if wide { 1.0 } else { 0.6 };
    }
    ""
}

/// Ce que l'écran écrit à la place d'une image, échappé, entre deux blancs. Rien pour une image du
/// message lui-même, qui se dessine, ni pour un cadre trop petit : les règles de `mailview`.
fn caption(attributes: &str) -> String {
    const LONGEST: usize = 200;
    let source = raw_attribute(attributes, "src").unwrap_or_default();
    let lead = source.trim_start().get(..5).unwrap_or_default();
    if lead.eq_ignore_ascii_case("data:")
        || source.trim_start().to_ascii_lowercase().starts_with("cid:")
    {
        return String::new();
    }
    let style = unescaped(raw_attribute(attributes, "style").unwrap_or_default());
    let style = style.to_ascii_lowercase();
    let declared = Declarations::of(&style);
    let less = |name: &str, least: f32| {
        let own = declared.last(name, |it| match read_length(it, 16.0) {
            Read::Value(size) if !it.ends_with('%') => Some(Some(size)),
            Read::Skip => None,
            _ => Some(None),
        });
        let plain = || {
            raw_attribute(attributes, name)?
                .trim()
                .trim_end_matches("px")
                .parse()
                .ok()
        };
        own.unwrap_or_else(plain).is_some_and(|it: f32| it < least)
    };
    if less("width", 48.0) || less("height", 16.0) {
        return String::new();
    }
    let alt = unescaped(raw_attribute(attributes, "alt").unwrap_or_default());
    let alt: String = alt.trim().chars().take(LONGEST).collect();
    if alt.is_empty() {
        return alt;
    }
    let alt = alt.replace('&', "&amp;").replace('<', "&lt;");
    format!(" {alt} ")
}

/// Ce dont un texte hérite.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// `display:none` ou opacité nulle : rien dedans ne peut se remontrer.
    gone: bool,
    opacity: f32,
    size: f32,
    /// Le retrait de la première ligne des blocs : sur un `<span>`, il ne fait rien.
    indent: f32,
    block: bool,
    /// Les marges gauches de tous ceux qui le portent. Un retrait suspendu s'y ajoute : `-3cm` dans
    /// une marge de `3cm`, comme Word l'écrit, commence au bord.
    left: f32,
}

/// Les balises que le retrait ne concerne pas : elles ne font pas de bloc.
const INLINE: &[&str] = &[
    "a", "abbr", "b", "big", "cite", "code", "del", "dfn", "em", "font", "i", "ins", "kbd", "mark",
    "q", "s", "samp", "small", "span", "strike", "strong", "sub", "sup", "time", "tt", "u", "var",
];

/// En pixels : une police plus petite est faite pour ne pas se lire.
const TINY: f32 = 4.0;

/// L'opacité au-dessous de laquelle même un texte noir ne se lit plus : le seuil de `mailview`.
const FAINT: f32 = 0.1;

/// Où une ligne n'est plus dans la page, en pixels. Franc : les ruses écrivent `-999px`, `-9999px`,
/// et aucune mise en page honnête n'en approche.
const PAGE: std::ops::RangeInclusive<f32> = -900.0..=5_000.0;

/// Au-delà, `mailview` oublie la longueur.
const LIMIT: f32 = 20_000.0;

impl Look {
    const PAGE: Self = Self {
        gone: false,
        opacity: 1.0,
        size: 16.0,
        indent: 0.0,
        block: true,
        left: 0.0,
    };

    fn is_on_page(&self) -> bool {
        PAGE.contains(&self.left)
    }

    fn is_seen(&self) -> bool {
        !self.gone && self.size >= TINY && self.is_on_page()
    }

    /// L'apparence dans cet élément.
    fn of(&self, name: &str, attributes: &str) -> Self {
        let mut inner = *self;
        inner.size *= match name {
            "small" | "sub" | "sup" | "h5" => 0.83,
            "h6" => 0.67,
            "h1" => 2.0,
            "h2" => 1.5,
            "h3" => 1.17,
            "big" => 1.2,
            _ => 1.0,
        };
        if name == "font"
            && let Some(size) = raw_attribute(attributes, "size").and_then(font_step)
        {
            inner.size = size;
        }
        let mut block = !INLINE.contains(&name);
        if let Some(style) = raw_attribute(attributes, "style") {
            let style = unescaped(style).to_ascii_lowercase();
            inner.dress(self, &Declarations::of(&style), &mut block);
        }
        inner.block = block;
        inner
    }

    fn dress(&mut self, parent: &Self, all: &Declarations<'_>, block: &mut bool) {
        // La taille d'abord : les `em` des autres la suivent.
        for (name, value) in all.in_order() {
            let read = match name {
                "font-size" => size(value, parent.size),
                "font" => font(value, parent.size),
                _ => continue,
            };
            match read {
                Read::Skip => {}
                Read::Unset => self.size = parent.size,
                Read::Unknown => self.size = 16.0,
                Read::Value(it) => self.size = it,
            }
        }
        let (mut hidden, mut opacity) = (false, 1.0);
        let (mut margin, mut padding) = (0.0, 0.0);
        for (name, value) in all.in_order() {
            match name {
                "display" if DISPLAYS.contains(&value) => {
                    hidden = value == "none";
                    *block = value != "inline";
                }
                "display" if value.contains("var(") => hidden = false,
                "opacity" => match resolved(value) {
                    Read::Value(it) => opacity = it,
                    Read::Skip => {}
                    Read::Unset | Read::Unknown => opacity = 1.0,
                },
                "text-indent" => {
                    match read_length(
                        value.split_whitespace().next().unwrap_or_default(),
                        self.size,
                    ) {
                        Read::Value(it) => self.indent = it,
                        Read::Skip => {}
                        Read::Unset => self.indent = parent.indent,
                        Read::Unknown => self.indent = 0.0,
                    }
                }
                "margin" | "margin-left" => {
                    margin = side(value, self.size).unwrap_or(margin);
                }
                "padding" | "padding-left" => {
                    padding = side(value, self.size).unwrap_or(padding);
                }
                _ => {}
            }
        }
        for it in [&mut self.indent, &mut margin, &mut padding] {
            if it.abs() > LIMIT {
                *it = 0.0;
            }
        }
        self.left += margin + padding;
        self.opacity *= opacity;
        self.gone |= hidden || self.opacity < FAINT;
    }
}

/// Les déclarations d'un attribut `style`, en minuscules : nom, valeur, `!important`.
pub(crate) struct Declarations<'a>(Vec<(&'a str, &'a str, bool)>);

impl<'a> Declarations<'a> {
    pub(crate) fn of(style: &'a str) -> Self {
        let read = crate::sanitize::declarations(style)
            .into_iter()
            .filter_map(|it| {
                let (name, value) = it.split_once(':')?;
                let (value, important) = match value.split_once('!') {
                    // `!` suivi d'autre chose annule la déclaration.
                    Some((value, word)) if word.trim() == "important" => (value, true),
                    Some(_) => return None,
                    None => (value, false),
                };
                Some((name.trim(), value.trim(), important))
            });
        Self(read.collect())
    }

    /// Dans l'ordre où elles gagnent : la dernière l'emporte, et `!important` passe devant toutes.
    pub(crate) fn in_order(&self) -> impl Iterator<Item = (&'a str, &'a str)> + '_ {
        [false, true].into_iter().flat_map(|rank| {
            self.0
                .iter()
                .filter(move |it| it.2 == rank)
                .map(|it| (it.0, it.1))
        })
    }

    /// Vrai si une déclaration porte ce nom.
    pub(crate) fn names(&self, wanted: &str) -> bool {
        self.0.iter().any(|it| it.0 == wanted)
    }

    /// Ce que vaut la dernière déclaration de ce nom que `valid` accepte.
    pub(crate) fn last<T>(&self, wanted: &str, valid: impl Fn(&str) -> Option<T>) -> Option<T> {
        let named = self.in_order().filter(|it| it.0 == wanted);
        named.filter_map(|it| valid(it.1)).last()
    }
}

/// Ce que le moteur ferait d'une valeur.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Read {
    /// Il la refuse : la déclaration d'avant reste en vigueur.
    Skip,
    /// `var()` sans secours : la valeur du parent, ou celle de départ quand elle ne s'hérite pas.
    Unset,
    /// Un calcul, qu'on ne fait pas.
    Unknown,
    Value(f32),
}

impl From<Option<f32>> for Read {
    fn from(it: Option<f32>) -> Self {
        it.map_or(Self::Skip, Self::Value)
    }
}

/// Le secours d'un `var(--x, secours)`, quand il est toute la valeur.
fn fallback(value: &str) -> Option<&str> {
    let inside = value.strip_prefix("var(")?.strip_suffix(')')?;
    let (_, fallback) = inside.split_once(',')?;
    // Équilibré, sinon la parenthèse retirée n'était pas la sienne.
    let mut depth = 0i32;
    let balanced = fallback.chars().all(|it| {
        depth += i32::from(it == '(') - i32::from(it == ')');
        depth >= 0
    });
    (balanced && depth == 0).then_some(fallback.trim())
}

/// Lit une valeur qui porte peut-être une fonction ; les autres passent à `plain`.
fn reading(mut value: &str, plain: impl Fn(&str) -> Read) -> Read {
    const CALCULATIONS: &[&str] = &["calc(", "min(", "max(", "clamp(", "env("];
    for _ in 0..8 {
        match fallback(value) {
            Some(it) => value = it,
            None => break,
        }
    }
    if value.contains("var(") {
        return if value.contains(',') {
            Read::Unknown
        } else {
            Read::Unset
        };
    }
    if CALCULATIONS.iter().any(|it| value.contains(it)) {
        return Read::Unknown;
    }
    if value.contains('(') {
        return Read::Skip;
    }
    plain(value)
}

/// Une opacité.
fn resolved(value: &str) -> Read {
    reading(value, |it| match (it, number(it)) {
        ("inherit", _) => Read::Unknown,
        ("initial" | "unset" | "revert", _) => Read::Unset,
        (_, Some((number, ""))) => Read::Value(number.clamp(0.0, 1.0)),
        (_, Some((number, "%"))) => Read::Value((number / 100.0).clamp(0.0, 1.0)),
        _ => Read::Skip,
    })
}

/// Une longueur en pixels. `whole` est ce que vaut `1em` ; un pourcentage se compte sur 800 pixels.
pub(crate) fn read_length(value: &str, whole: f32) -> Read {
    reading(value, |it| match it {
        "inherit" | "unset" => Read::Unset,
        "initial" | "revert" => Read::Value(0.0),
        _ => length(it, whole, 800.0).into(),
    })
}

/// La marge gauche que donne cette valeur, d'un côté ou des quatre. `None` : refusée.
///
/// Un pourcentage est de la largeur du parent : emboîtés, ils ne s'additionnent pas. Seul un
/// pourcentage démesuré compte.
fn side(value: &str, em: f32) -> Option<f32> {
    if value.contains('(') {
        return Some(0.0);
    }
    let one = |it: &str| match it {
        "auto" | "inherit" | "initial" | "unset" | "revert" => Some(0.0),
        _ => {
            let pixels = length(it, em, 800.0)?;
            Some(if it.ends_with('%') && pixels < 1_600.0 {
                0.0
            } else {
                pixels
            })
        }
    };
    let all: Option<Vec<f32>> = value.split_whitespace().map(one).collect();
    match all?.as_slice() {
        [it] | [_, it] | [_, it, _] | [_, _, _, it] => Some(*it),
        _ => None,
    }
}

/// Une taille de police en pixels.
fn size(value: &str, parent: f32) -> Read {
    reading(value, |it| {
        Read::Value(match it {
            "inherit" | "unset" => return Read::Unset,
            "smaller" => parent * 0.83,
            "larger" => parent * 1.2,
            "xx-small" => 9.0,
            "x-small" => 10.0,
            "small" => 13.0,
            "initial" | "revert" | "medium" => 16.0,
            "large" => 18.0,
            "x-large" => 24.0,
            "xx-large" => 32.0,
            "xxx-large" => 48.0,
            _ => return length(it, parent, parent).filter(|it| *it >= 0.0).into(),
        })
    })
}

/// La taille que donne `font`. Sans famille après la taille, le moteur refuse la déclaration.
fn font(value: &str, parent: f32) -> Read {
    const BEFORE: &[&str] = &[
        "normal",
        "italic",
        "oblique",
        "small-caps",
        "bold",
        "bolder",
        "lighter",
        "condensed",
        "semi-condensed",
        "extra-condensed",
        "ultra-condensed",
        "expanded",
        "semi-expanded",
        "extra-expanded",
        "ultra-expanded",
    ];
    if value.contains('(') {
        // Une fonction n'est pas toujours la taille : on ne sait pas laquelle c'est.
        return reading(value, |_| Read::Skip);
    }
    if matches!(value, "inherit" | "unset") {
        return Read::Unset;
    }
    if matches!(
        value,
        "initial" | "caption" | "icon" | "menu" | "message-box" | "small-caption" | "status-bar"
    ) {
        return Read::Value(16.0);
    }
    // `12px / 0 Arial`, comme l'assainisseur l'écrit : la barre et l'interligne tiennent à la taille.
    let value = value.replace('/', " / ");
    let mut words = value.split_whitespace().skip_while(|it| {
        BEFORE.contains(it) || it.parse::<u16>().is_ok_and(|it| (1..=1000).contains(&it))
    });
    let found = words.next().map_or(Read::Skip, |it| size(it, parent));
    let mut next = words.next();
    if next == Some("/") {
        let line = words.next().unwrap_or_default();
        if line != "normal" && number(line).is_none() {
            return Read::Skip;
        }
        next = words.next();
    }
    let named = next.is_some_and(|it| it.starts_with(|c: char| !c.is_ascii_digit() && c != ','));
    if named { found } else { Read::Skip }
}

/// La taille que donne `<font size=…>` : de un à sept, ou à partir de trois avec un signe.
fn font_step(raw: &str) -> Option<f32> {
    let raw = raw.trim();
    let digits = raw.trim_start_matches(['+', '-']);
    let end = digits.find(|c: char| !c.is_ascii_digit());
    let step: i32 = digits[..end.unwrap_or(digits.len())].parse().ok()?;
    let step = match raw.as_bytes().first() {
        Some(b'+') => 3i32.saturating_add(step),
        Some(b'-') => 3i32.saturating_sub(step),
        _ => step,
    };
    Some(match step {
        ..=1 => 10.0,
        2 => 13.0,
        3 => 16.0,
        4 => 18.0,
        5 => 24.0,
        6 => 32.0,
        7.. => 48.0,
    })
}

/// Les valeurs de `display` : une autre est ignorée, et la déclaration d'avant reste en vigueur.
const DISPLAYS: &[&str] = &[
    "none",
    "block",
    "inline",
    "inline-block",
    "flow-root",
    "list-item",
    "contents",
    "flex",
    "inline-flex",
    "grid",
    "inline-grid",
    "table",
    "inline-table",
    "table-row",
    "table-cell",
    "table-caption",
    "table-column",
    "table-column-group",
    "table-row-group",
    "table-header-group",
    "table-footer-group",
    "inherit",
    "initial",
    "unset",
    "revert",
];

/// Une longueur en pixels, `None` si le moteur la refuserait.
fn length(value: &str, em: f32, whole: f32) -> Option<f32> {
    let (number, unit) = number(value)?;
    let one = match unit {
        "px" => 1.0,
        "pt" => 4.0 / 3.0,
        "pc" | "rem" => 16.0,
        "in" => 96.0,
        "cm" => 37.8,
        "mm" => 3.78,
        "q" => 0.945,
        "em" => em,
        "%" => whole / 100.0,
        "ex" | "ch" => em / 2.0,
        // La fenêtre, supposée de 800 pixels.
        "vw" | "vh" | "vmin" | "vmax" => 8.0,
        // Sans unité, seul zéro est une longueur.
        "" => return (number == 0.0).then_some(0.0),
        _ => return None,
    };
    Some(number * one)
}

/// Un nombre et ce qui le suit.
fn number(value: &str) -> Option<(f32, &str)> {
    // `inf` et `nan` se lisent comme des nombres en Rust, pas en CSS.
    if value.len() > 40 || !value.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c)) {
        return None;
    }
    (1..=value.len())
        .rev()
        .filter(|at| value.is_char_boundary(*at))
        .find_map(|at| {
            let read = value[..at]
                .parse::<f32>()
                .ok()
                .filter(|it| it.is_finite())?;
            Some((read, &value[at..]))
        })
}

/// Une valeur d'attribut, ses entités décodées. Pas [`crate::text::to_text`] : un `<` écrit dans une
/// chaîne CSS y ferait disparaître les déclarations qui le suivent.
fn unescaped(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let (decoded, consumed) = crate::text::entity(rest, at);
        out.push(decoded.unwrap_or('&'));
        rest = &rest[at + consumed.max(1)..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(html: &str) -> String {
        text(&crate::clean(html, crate::Policy::default()).html)
    }

    #[test]
    fn the_lines_of_the_screen_are_kept() {
        assert_eq!(
            seen(
                "<p>Bonjour,</p><p>un<br>deux</p><blockquote><p>cité</p><p>encore</p></blockquote><ul><li>a</li><li>b</li></ul>"
            ),
            "Bonjour,\n\nun\ndeux\n\n> cité\n>\n> encore\n\n- a\n- b"
        );
    }

    /// « Voir le point 2 » désigne quelque chose, et une liste citée reste citée.
    #[test]
    fn numbers_and_quotes_are_kept_on_every_kind_of_line() {
        assert_eq!(
            seen(
                "<ol start=3><li>c</li><li><p>d</p><p>suite</p><ul><li>e</li></ul></li><li>f</li></ol>"
            ),
            "3. c\n\n4. d\n\n  suite\n\n  - e\n5. f"
        );
        assert_eq!(
            seen("<ol type=a start=26><li>z</li><li>aa</li></ol>"),
            "z. z\naa. aa"
        );
        assert_eq!(
            seen("<ol type=I start=4><li>x</li></ol><ol type=A start=-1><li>y</li></ol>"),
            "IV. x\n\n-1. y"
        );
        let cited =
            "<blockquote><ul><li>a</li></ul><h2>titre</h2><pre>code</pre></blockquote><p>moi</p>";
        assert_eq!(seen(cited), "> - a\n>\n> titre\n>\n> code\n\nmoi");
    }

    /// Un transfert et un modèle n'ont pas le HTML : l'adresse suit le texte. Une citation s'en passe.
    #[test]
    fn a_link_gives_its_address_once() {
        let read = |html: &str| read(&crate::clean(html, crate::Policy::default()).html);
        let one =
            read("<p><a href='https://x.invalid/suivi/42'>Suivre <b>le colis</b> </a>vite</p>");
        assert_eq!(
            one.text,
            "Suivre le colis <https://x.invalid/suivi/42> vite"
        );
        assert_eq!(one.quote.as_deref(), Some("Suivre le colis vite"));
        for (html, text) in [
            // Elle y est déjà : entière, ou sans ce que personne n'écrit.
            ("<a href='https://x.invalid/'>x.invalid</a>", "x.invalid"),
            (
                "<a href='mailto:a@x.invalid'>a@x.invalid</a>",
                "a@x.invalid",
            ),
            (
                "<a href='https://x.invalid/a'>ici : https://x.invalid/a</a>",
                "ici : https://x.invalid/a",
            ),
            // Le texte annonce une autre adresse que la vraie : les deux se lisent.
            (
                "<a href='https://y.invalid/'>https://x.invalid/</a>",
                "https://x.invalid/ <https://y.invalid/>",
            ),
            (
                "<a href='https://y.invalid'>https://y.invalid.x.invalid</a>",
                "https://y.invalid.x.invalid <https://y.invalid>",
            ),
            // Une image, un titre et un bouton du même lien : une seule adresse.
            (
                "<a href='https://x.invalid/a'><img alt='Photo'></a><p><a href='https://x.invalid/a'>Lire</a></p><p>fin</p>",
                "Photo\n\nLire <https://x.invalid/a>\n\nfin",
            ),
            (
                "<a href='https://x.invalid/a'>un</a> <a href='https://x.invalid/b'>deux</a>",
                "un <https://x.invalid/a> deux <https://x.invalid/b>",
            ),
        ] {
            assert_eq!(read(html).text, text, "{html}");
        }
        assert_eq!(read("<p>sans lien</p>").quote, None);
        let long = format!("<a href='https://x.invalid/{}'>ici</a>", "a".repeat(3_000));
        assert_eq!(
            read(&long).text,
            "ici <adresse trop longue pour être reprise>"
        );
        assert!(
            !read("<a href='https://x.invalid/a b&#10;c'>ici</a>")
                .text
                .contains('\n')
        );
    }

    #[test]
    fn a_cut_message_says_so() {
        let read = |lines: usize| read(&"<p>x</p>".repeat(lines));
        assert!(!read(19_999).cut);
        assert!(read(20_001).cut);
    }

    #[test]
    fn what_a_style_hides_is_not_text() {
        for style in [
            "display:none",
            "display : None !important; display:block",
            "display:none;display:sottise",
            "font-family:'<b';display:none",
            "opacity:0",
            "opacity:0%",
            "opacity:.01",
            "font-size:0",
            "font-size:0px",
            "font-size:1px",
            "font:0/0 a",
            "font:0 / 0 a",
            "font-size:var(--x,0)",
            // Le moteur refuse la seconde valeur : la première reste.
            "font-size:0;font-size:14zz",
            "font-size:0;font-size:14 px",
            "font-size:0;font-size:1..5px",
            "font-size:0;font:14px",
            "font-size:0;font:14px/1",
            "opacity:0;opacity:1zz",
            "opacity:0;opacity:5px",
            "display:none;display:block sottise",
            "display:none;display:block!sottise",
            "font:bold 0px Arial",
            "text-indent:-9999px",
            "text-indent:-999px",
            "text-indent:9999px",
            "margin-left:9999px",
            "margin:0 0 0 9999px",
            "padding-left:9999px",
            "font-size:3px;line-height:20px",
            "height:0;overflow:hidden",
            "max-height:0px;overflow:hidden;display:block !important",
        ] {
            let html = format!("<div style=\"{style}\">CACHE</div><p>montré</p>");
            assert_eq!(seen(&html), "montré", "{style}");
            let html = format!("<p>a <span style=\"{style}\">CACHE</span>b</p>");
            if !style.starts_with("text-indent") {
                assert_eq!(seen(&html), "a b", "{style}");
            }
        }
    }

    /// Le contrôle inverse : un texte qui se voit ne se perd pas.
    #[test]
    fn what_is_shown_stays() {
        for style in [
            "",
            "display:block",
            "display:none;display:block",
            "visibility:hidden",
            "opacity:1",
            "opacity:50%",
            "font-size:9px",
            "font:700 12px Arial",
            "font:12px/0 Arial",
            "text-indent:-18pt",
            // Un retrait suspendu, comme Word l'écrit pour une définition.
            "margin-left:3.0cm;text-indent:-3.0cm",
            "margin:0cm 0cm 0cm 106.2pt;text-indent:-106.2pt",
            "padding-left:950px;text-indent:-950px",
            "text-indent:-300px",
            "margin-left:300px",
            // Un calcul est tenu pour visible, `var()` prend la valeur du parent.
            "font-size:calc(var(--scale-factor)*11.00px)",
            "font-size:var(--taille)",
            "font-size:0;font-size:var(--taille)",
            "font-size:clamp(14px, 2vw, 18px)",
            "font-size:min(16px, 4vw)",
            "line-height:calc(1em + 6px)",
            "line-height:var(--interligne)",
            "opacity:var(--tw-opacity)",
            "opacity:0;opacity:var(--tw-opacity)",
            "text-indent:var(--retrait)",
            "text-indent:calc(-9999px)",
            "font:var(--police)",
            "font-size:14",
            "display:none!sottise",
            "display:none none",
            // Une ligne écrasée se dessine quand même.
            "line-height:0",
            "line-height:1px",
            "font:12px / 0 Arial",
            "color:#999",
            "color:navy",
            // Le moteur lui redonne une encre lisible.
            "color:#fff",
            "color:transparent",
            "line-height:1",
            "line-height:100%",
            "line-height:normal",
            "height:0",
            "max-height:0",
            "height:20px;overflow:hidden",
        ] {
            let html = format!("<div style=\"{style}\">vu</div>");
            assert_eq!(seen(&html), "vu", "{style}");
        }
        // Un retrait suspendu s'hérite avec la marge qui le compense.
        assert_eq!(
            seen("<div style='margin-left:950px;text-indent:-950px'><p>un</p><p>deux</p></div>"),
            "un\n\ndeux"
        );
        // Un retrait ne pousse que la première ligne : la suite se lit.
        for (html, text) in [
            ("<p style='text-indent:-9999px'>Titre<br>vu</p>", "vu"),
            (
                "<div style='text-indent:-9999px'>Titre<p style='text-indent:0'>vu</p>aussi</div>",
                "vu\n\naussi",
            ),
            ("<p style='text-indent:9999px'>Titre vu</p>", "vu"),
            (
                "<p style='text-indent:-9999px'>Un <b>titre</b> <i>caché</i></p>vu",
                "vu",
            ),
        ] {
            assert_eq!(seen(html), text, "{html}");
        }
        let long = format!("<p style='text-indent:-999px'>{}vu</p>", "mot ".repeat(150));
        let long = seen(&long);
        assert!(long.ends_with("mot vu") && long.len() < 550, "{long}");
        // Un `text-indent` sur un `<span>` ne déplace rien.
        assert_eq!(
            seen("<p><span style='text-indent:-9999px'>vu</span></p>"),
            "vu"
        );
    }

    #[test]
    fn a_child_redefines_size_and_line_but_not_display() {
        assert_eq!(
            seen(
                "<table><tr><td style='font-size:0'>x<div style='font-size:14px'>vu</div></td></tr></table>"
            ),
            "vu"
        );
        assert_eq!(
            seen("<div style='font-size:0'><b style='font-size:2em'>x</b></div>"),
            ""
        );
        for (inside, shown) in [
            ("<font size=x>", ""),
            ("<font size=1>", "vu"),
            ("<span style='font-size:medium'>", "vu"),
            ("<span style='font-size:larger'>", ""),
        ] {
            let html = format!("<div style='font-size:0'>{inside}vu</div>");
            assert_eq!(seen(&html), shown, "{inside}");
        }
        assert_eq!(seen(&format!("{}x", "<small>".repeat(12))), "");
        assert_eq!(seen(&format!("{}vu", "<small>".repeat(3))), "vu");
        for parent in ["display:none", "opacity:0"] {
            let html = format!(
                "<div style='{parent}'><p style='display:block;opacity:1;font-size:20px'>x</p></div>y"
            );
            assert_eq!(seen(&html), "y", "{parent}");
        }
        // Une balise sans contenu dans un bloc caché ne décale pas la pile.
        assert_eq!(
            seen("<div style='display:none'>a<br>b<img alt=z><hr>c</div>vu"),
            "vu"
        );
    }

    #[test]
    fn a_message_of_images_gives_their_captions() {
        for (html, text) in [
            ("<img alt='Soldes'><img alt=''>", "Soldes"),
            ("<img alt='logo'><p>texte</p>", "logo\n\ntexte"),
            (
                "<p>Votre code : <img alt='48 &lt;b&gt; 21'>.</p>",
                "Votre code : 48 <b> 21 .",
            ),
            ("<div style='display:none'><img alt='x'></div>", ""),
            ("<img alt=x style='display:none'>", ""),
            // Le cadre a sa propre taille de police.
            ("<td style='font-size:0'><img alt=x width=200></td>", "x"),
            // Une image du message se dessine ; un cadre trop petit reste vide.
            ("<img alt=x src='data:image/png;base64,AAAA'>", ""),
            ("<img alt=x width=1 height=1>", ""),
            ("<img alt=x width=200 style='width:20px'>", ""),
        ] {
            assert_eq!(seen(html), text, "{html}");
        }
        let long = format!("<img alt='{}FIN'>", "é".repeat(200));
        assert_eq!(seen(&long), "é".repeat(200));
    }

    /// Une entrée hostile donne une sortie plus pauvre, jamais une panique.
    #[test]
    fn broken_input_never_panics() {
        for html in [
            "",
            "<",
            "<p style=",
            "<p style=\"",
            "</p></p>é",
            "<p style=\"color:#é\">é</p>",
            "<p style=\"color:rgb(\">é</p>",
            "<p style=\"font-size:é\">é</p>",
            "<p style=\"font-size:1é\">é</p>",
            "<é style=\"\">é",
            "<p style=\"font-size:var(var(var(,),),é)\">é</p>",
            "<p style=\"font:é/é é;margin:é é é é é;opacity:é%\">é</p>",
            "<ol start=99999999999><li>é</ol><ol start=2147483647><li>é<li>é</ol>",
            "<ol type=é><li>é</ol><font size=é>é</font><img alt='é' src='daté'>",
            "<a href='hé'>é</a><a href='https://é'>é",
            "a & b &é; <3 é",
        ] {
            let _ = text(html);
            let _ = seen(html);
        }
        let deep = "<div style='font-size:0'>".repeat(20_000);
        let _ = text(&deep);
    }
}
