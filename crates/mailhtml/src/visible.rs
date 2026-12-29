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
//! pire que citer un texte caché d'une façon rare. Seule cache une valeur **comprise** : une unité, une
//! fonction, un mot-clé inconnus rendent le texte, même après une règle qui le cachait et même si le
//! moteur les refuse. Un retrait ne cache que s'il est démesuré, sur une ligne rangée à gauche.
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

/// Ce qui remplace les adresses des liens quand elles feraient couper le texte.
pub const WITHOUT_LINKS: &str =
    "[Les adresses des liens n'ont pas été reprises : le message est trop long.]";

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
                // Un signe qui retourne la ligne ferait lire l'adresse qui suit à l'envers.
                let inside = run.style.link.is_some();
                let text = without_tricks(&run.text, inside);
                link.added |= text.len() < run.text.len();
                if inside {
                    // Sans les liants gardés : ils ne font jamais passer ce texte pour l'adresse.
                    link.said.extend(text.chars().filter(|it| !is_unseen(*it)));
                }
                out.push_str(&text);
            } else {
                out.push_str(&run.text);
            }
        }
        out.truncate(out.trim_end().len());
    }
    link.follow(None, &mut out);
    (out, link.added)
}

/// Le texte sans ce qui retourne la ligne ni, dans un lien, ce qui ne se voit pas.
///
/// Sauf un liant entre deux signes qui en ont l'usage : sans lui, « 👨‍👩‍👧 » se défait en trois
/// personnes, et un mot persan ou hindi change de forme. Le latin, le grec et le cyrillique ne s'en
/// servent pas, et un signe caché y déguiserait un nom de site : ils sont avant U+0600, sauf leurs
/// lettres accentuées (U+1E00 à U+1FFF) et de pleine chasse (U+FF00 à U+FFEF).
fn without_tricks(text: &str, inside: bool) -> String {
    let joined = |it: Option<char>| {
        it.is_some_and(|c| {
            let latin = matches!(c, '\u{1e00}'..='\u{1fff}' | '\u{ff00}'..='\u{ffef}');
            c >= '\u{600}' && !latin && !c.is_whitespace() && !hides_in_a_link(c)
        })
    };
    let mut out = String::with_capacity(text.len());
    let mut before = None;
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        let joins =
            matches!(c, '\u{200c}' | '\u{200d}') && joined(before) && joined(rest.peek().copied());
        if !is_bidi(c) && (!inside || !is_unseen(c) || joins) {
            out.push(c);
        }
        before = Some(c);
    }
    out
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
        // Le même pointeur d'abord : une adresse peut peser cent mille signes, et couvrir autant de
        // fragments.
        let same = match (&self.open, next) {
            (Some(open), Some(next)) => Arc::ptr_eq(open, next) || open == next,
            (None, None) => true,
            _ => false,
        };
        if same {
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
                // Une adresse n'a ni blanc, ni chevron, ni signe invisible : ils couperaient ou
                // déguiseraient celle qu'on écrit.
                let odd = c.is_whitespace() || c.is_control() || hides_in_a_link(c);
                if odd || matches!(c, '<' | '>') {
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

/// Vrai si le texte du lien donne déjà son adresse, et n'en montre aucune autre.
///
/// Ce qu'on peut omettre est ce qui ne trompe pas : `https://`, la casse du domaine, la barre finale. Un
/// `http://` montré `https://` ou un chemin d'une autre casse sont une autre adresse.
fn same_address(said: &str, url: &str) -> bool {
    let bare = |it: &str| {
        let it = it.trim_end_matches('/');
        let end = it.find(['/', '?', '#']).unwrap_or(it.len());
        format!("{}{}", it[..end].to_ascii_lowercase(), &it[end..])
    };
    let is_it = |word: &str| {
        if word == url {
            return true;
        }
        let Some((scheme, rest)) = url.split_once(':') else {
            return false;
        };
        match (word.split_once("://"), rest.strip_prefix("//")) {
            (Some((shown, word)), Some(rest)) => {
                shown.eq_ignore_ascii_case(scheme) && bare(word) == bare(rest)
            }
            // « nom@domaine » sur un lien du Web : c'est une adresse de courrier qu'on lit.
            (None, Some(rest)) => !word.contains('@') && bare(word) == bare(rest),
            (None, None) => word.eq_ignore_ascii_case(rest),
            (Some(_), None) => false,
        }
    };
    let said = said.trim();
    if is_it(said) {
        return true;
    }
    // L'adresse au milieu d'une phrase : les autres mots n'en ont pas l'air.
    let mut found = false;
    for word in said.split_whitespace() {
        if word == url {
            found = true;
            continue;
        }
        let word = word.trim_matches(|c: char| c.is_ascii_punctuation());
        if word
            .chars()
            .any(|c| !c.is_alphanumeric() && !matches!(c, '-' | '\'' | '’'))
        {
            return false;
        }
    }
    found
}

/// Un signe qui ne se voit pas, sens d'écriture compris, dans l'adresse d'un lien.
#[must_use]
pub const fn hides_in_a_link(c: char) -> bool {
    is_bidi(c) || is_unseen(c)
}

/// Un signe qui change le sens d'écriture, celui d'à côté compris.
const fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Un signe sans dessin. Les mêmes que `mailapi::filename::is_invisible`, qui dépend de cette caisse.
const fn is_unseen(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200d}'
            | '\u{2060}'..='\u{2065}'
            | '\u{206a}'..='\u{206f}'
            | '\u{2800}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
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
    let mut beside = false;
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
            if look.flow != Flow::Inline {
                away = None;
            }
            look = stack.pop().unwrap_or(Look::PAGE);
            continue;
        }
        let attributes = tag.attributes(html);
        let inner = look.of(tag.name, attributes);
        if tag.name == "img" {
            // Le cadre a sa propre taille de police : celle d'ici ne le cache pas. Et sa largeur, qu'on
            // ne sait pas, peut ramener dans la page une ligne poussée.
            away = None;
            if !inner.gone && inner.is_on_page() {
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
            // Ce qui est à côté d'une boîte flottante commence après elle.
            beside |= look.adrift && !matches!(tag.name, "td" | "th");
            let mut start = look.left + look.indent;
            if start < 0.0 && (look.adrift || beside) {
                start = (start + *PAGE.end()).min(0.0);
            }
            match look.flow {
                Flow::Inline => {}
                Flow::Unsure => away = None,
                Flow::Block => {
                    let pushed = look.is_from_left() && !PAGE.contains(&start);
                    away = pushed.then_some((-start).max(0.0));
                }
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
        // Une écriture de droite à gauche range la ligne autrement.
        if matches!(c, '\u{0590}'..='\u{08ff}' | '\u{fb1d}'..='\u{fefc}') || is_bidi(c) {
            *away = None;
            return text;
        }
        if c.is_ascii_whitespace() {
            if started && *left <= 0.0 {
                *away = None;
                return &text[at..];
            }
            *left -= size * 0.4;
            continue;
        }
        started = true;
        *left -= size * 1.2;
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
    // Une taille qu'on ne lit pas n'est pas une petite taille, et l'attribut ne la remplace pas.
    let less = |name: &str, least: f32| {
        let own = declared.last(name);
        let size = match own {
            Some(value) => ["px", "pt"]
                .iter()
                .zip([1.0, 4.0 / 3.0])
                .find_map(|(unit, one)| {
                    let (number, rest) = number(value)?;
                    (rest == *unit).then_some(number * one)
                }),
            None => raw_attribute(attributes, name)
                .and_then(|it| it.trim().trim_end_matches("px").parse().ok()),
        };
        size.is_some_and(|it: f32| (0.0..least).contains(&it))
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
    /// En pixels ; infinie quand on ne la connaît pas : tout ce qui s'en déduit se voit alors.
    size: f32,
    /// Le retrait de la première ligne des blocs : sur un `<span>`, il ne fait rien.
    indent: f32,
    /// Vrai si les lignes sont rangées à gauche, vont de gauche à droite, et si leurs lettres n'ont pas
    /// d'écart à elles : ailleurs, ni un retrait ni une marge ne disent où tombe le texte.
    aligned: bool,
    ltr: bool,
    even: bool,
    /// Vrai si la boîte peut commencer loin du bord : une cellule, une boîte flottante ou centrée, une
    /// marge qu'on ne compte pas. Un retrait n'y cache que s'il est plus grand que toute page.
    adrift: bool,
    flow: Flow,
    /// Les marges gauches de tous ceux qui le portent. Un retrait suspendu s'y ajoute : `-3cm` dans
    /// une marge de `3cm`, comme Word l'écrit, commence au bord.
    left: f32,
}

/// Ce qu'un élément fait de la ligne en cours.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Block,
    Inline,
    /// On ne sait pas : la ligne se voit.
    Unsure,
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
        aligned: true,
        ltr: true,
        even: true,
        adrift: false,
        flow: Flow::Block,
        left: 0.0,
    };

    fn is_from_left(&self) -> bool {
        self.aligned && self.ltr && self.even
    }

    fn is_on_page(&self) -> bool {
        !self.is_from_left() || PAGE.contains(&self.left)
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
            && let Some(size) = raw_attribute(attributes, "size")
        {
            inner.size = font_step(size).unwrap_or(f32::INFINITY);
        }
        inner.aligned &= !matches!(name, "center" | "th" | "caption");
        if let Some(side) = raw_attribute(attributes, "align") {
            let left = starts_left(side.trim());
            // Sur un tableau ou une image, il place la boîte et non ses lignes.
            let places = matches!(name, "table" | "img" | "hr");
            inner.aligned = left && (inner.aligned || !places);
        }
        // Leur marge de départ vient du moteur, et un tableau se place comme il veut.
        inner.adrift |= matches!(
            name,
            "td" | "th" | "table" | "ul" | "ol" | "dd" | "blockquote" | "figure" | "center"
        );
        if let Some(way) = raw_attribute(attributes, "dir") {
            inner.ltr = way.trim().eq_ignore_ascii_case("ltr");
        }
        inner.flow = if INLINE.contains(&name) {
            Flow::Inline
        } else {
            Flow::Block
        };
        if let Some(style) = raw_attribute(attributes, "style") {
            let style = unescaped(style).to_ascii_lowercase();
            // Une rangée et une cellule n'ont pas de marge.
            let boxed = !matches!(name, "tr" | "td" | "th" | "thead" | "tbody" | "tfoot");
            inner.dress(self, &Declarations::of(&style), boxed);
        }
        inner
    }

    fn dress(&mut self, parent: &Self, all: &Declarations<'_>, boxed: bool) {
        // La taille d'abord : les `em` des autres la suivent.
        for (name, value) in all.in_order() {
            let read = match name {
                "font-size" => size(value, parent.size),
                "font" => font(value, parent.size),
                _ => continue,
            };
            self.size = match read {
                Read::Parent => parent.size,
                Read::Unknown => f32::INFINITY,
                Read::Value(it) => it,
            };
        }
        let (mut hidden, mut opacity) = (false, 1.0);
        let (mut margin, mut padding) = (0.0, 0.0);
        let mut floats = false;
        for (name, value) in all.in_order() {
            match name {
                "display" => {
                    hidden = value == "none";
                    self.flow = match value {
                        "block" | "list-item" => Flow::Block,
                        "inline-block" | "table" | "table-cell" => {
                            self.adrift = true;
                            Flow::Block
                        }
                        "inline" => Flow::Inline,
                        _ => Flow::Unsure,
                    };
                }
                "opacity" => {
                    opacity = match transparency(value) {
                        Read::Value(it) => it,
                        Read::Parent | Read::Unknown => 1.0,
                    };
                }
                "text-indent" => {
                    // Un pourcentage est de la largeur du parent, comptée au plus étroit.
                    let read = reading(value, |it| match it {
                        "inherit" => Read::Parent,
                        _ => length(it, self.size, 200.0).into(),
                    });
                    self.indent = match read {
                        Read::Value(it) => it,
                        Read::Parent => parent.indent,
                        Read::Unknown => 0.0,
                    };
                }
                "text-align" => self.aligned = starts_left(value),
                "direction" => self.ltr = value == "ltr",
                "float" => floats = value != "none",
                "letter-spacing" | "word-spacing" => self.even &= value == "normal",
                "margin" | "margin-left" => {
                    let known = side(value, self.size);
                    self.adrift |= known.is_none();
                    margin = known.unwrap_or(0.0);
                }
                "padding" | "padding-left" => {
                    let known = side(value, self.size);
                    self.adrift |= known.is_none();
                    padding = known.unwrap_or(0.0);
                }
                _ => {}
            }
        }
        // Dans une ligne, une boîte pousse ce qui la suit d'une largeur qu'on ne compte pas.
        let wide = ["margin", "padding", "border", "float"];
        let boxes = |it: &(&str, &str)| wide.iter().any(|wide| it.0.starts_with(wide));
        if self.flow == Flow::Inline && all.in_order().any(|it| boxes(&it)) {
            self.flow = Flow::Unsure;
        }
        self.adrift |= floats;
        for it in [&mut self.indent, &mut margin, &mut padding] {
            if !it.is_finite() || it.abs() > LIMIT {
                *it = 0.0;
            }
        }
        if boxed && !floats && self.flow == Flow::Block {
            self.left += margin + padding;
        }
        self.opacity *= opacity;
        self.gone |= hidden || self.opacity < FAINT;
    }
}

/// Vrai si cet alignement range les lignes à gauche.
fn starts_left(value: &str) -> bool {
    ["left", "start", "justify"]
        .iter()
        .any(|it| value.eq_ignore_ascii_case(it))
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

    /// La dernière valeur écrite sous ce nom.
    pub(crate) fn last(&self, wanted: &str) -> Option<&'a str> {
        let named = self.in_order().filter(|it| it.0 == wanted);
        named.last().map(|it| it.1)
    }
}

/// Ce qu'on comprend d'une valeur.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Read {
    /// Une unité, une fonction, un mot qu'on ne connaît pas, ou une faute que le moteur refuserait : dans
    /// le doute, ce qui en dépend se voit.
    Unknown,
    /// `var()` sans secours : la valeur du parent, ou celle de départ quand elle ne s'hérite pas.
    Parent,
    Value(f32),
}

impl From<Option<f32>> for Read {
    fn from(it: Option<f32>) -> Self {
        it.map_or(Self::Unknown, Self::Value)
    }
}

/// Lit une valeur qui est peut-être un `var()` ; les autres passent à `plain`.
fn reading(mut value: &str, plain: impl Fn(&str) -> Read) -> Read {
    for _ in 0..8 {
        let Some(inside) = value
            .strip_prefix("var(--")
            .and_then(|it| it.strip_suffix(')'))
        else {
            break;
        };
        let named = |it: &str| {
            it.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
        };
        match inside.split_once(',') {
            None if named(inside) => return Read::Parent,
            Some((name, fallback)) if named(name.trim_end()) => value = fallback.trim(),
            _ => return Read::Unknown,
        }
    }
    if value.contains('(') {
        return Read::Unknown;
    }
    plain(value)
}

/// Une opacité.
fn transparency(value: &str) -> Read {
    reading(value, |it| match number(it) {
        Some((number, "")) => Read::Value(number.clamp(0.0, 1.0)),
        Some((number, "%")) => Read::Value((number / 100.0).clamp(0.0, 1.0)),
        _ => Read::Unknown,
    })
}

/// Une longueur en pixels. `whole` est ce que vaut `1em` ; un pourcentage se compte sur 800 pixels.
pub(crate) fn read_length(value: &str, whole: f32) -> Read {
    reading(value, |it| match it {
        "inherit" => Read::Parent,
        _ => length(it, whole, 800.0).into(),
    })
}

/// La marge gauche que donne cette valeur, d'un côté ou des quatre. `None` si on ne la comprend pas, ou si
/// elle dépend de la largeur du parent : `auto`, un pourcentage.
fn side(value: &str, em: f32) -> Option<f32> {
    let words: Vec<&str> = value.split_whitespace().collect();
    let left = match words[..] {
        [it] | [_, it] | [_, it, _] | [_, _, _, it] => it,
        _ => return None,
    };
    // Un seul côté refusé annule les quatre.
    if words
        .iter()
        .any(|it| *it != "auto" && length(it, 16.0, 1.0).is_none())
    {
        return None;
    }
    length(left, em, 1.0).filter(|it| it.is_finite() && !left.ends_with('%'))
}

/// Une taille de police en pixels.
fn size(value: &str, parent: f32) -> Read {
    reading(value, |it| {
        Read::Value(match it {
            "inherit" | "unset" => return Read::Parent,
            "smaller" => parent * 0.83,
            "larger" => parent * 1.2,
            "xx-small" => 9.0,
            "x-small" => 10.0,
            "small" => 13.0,
            "initial" | "medium" => 16.0,
            "large" => 18.0,
            "x-large" => 24.0,
            "xx-large" => 32.0,
            "xxx-large" => 48.0,
            _ => return length(it, parent, parent).filter(|it| *it >= 0.0).into(),
        })
    })
}

/// La taille que donne `font`. Le moteur refuse une déclaration dont un seul mot est de trop : tout est
/// donc relu, et ce qu'on ne reconnaît pas rend la taille inconnue.
fn font(value: &str, parent: f32) -> Read {
    reading(value, |it| font_size(it, parent).unwrap_or(Read::Unknown))
}

fn font_size(value: &str, parent: f32) -> Option<Read> {
    if matches!(value, "inherit" | "unset") {
        return Some(Read::Parent);
    }
    // `12px / 0 Arial`, comme l'assainisseur l'écrit : la barre et l'interligne tiennent à la taille.
    let (before, family) = match value.split_once('/') {
        Some((before, after)) => {
            let (line, family) = after.trim_start().split_once(' ')?;
            let sound = line == "normal"
                || number(line).is_some_and(|it| it.0 >= 0.0 && it.1.is_empty())
                || length(line, 1.0, 1.0).is_some_and(|it| it >= 0.0);
            if !sound {
                return None;
            }
            (before.trim_end(), family)
        }
        None => {
            // La famille suit le premier mot qui est une taille.
            let at = value.split_whitespace().find(|it| !is_style_word(it))?;
            let end = at.as_ptr() as usize - value.as_ptr() as usize + at.len();
            value.split_at(end)
        }
    };
    let mut words: Vec<&str> = before.split_whitespace().collect();
    let found = size(words.pop()?, parent);
    // Au plus un de chaque : style, variante, graisse, largeur. Un seul suffit à nos besoins.
    let odd = words.iter().filter(|it| **it != "normal").count() > 1;
    let family = family.trim();
    let named = family.split(',').all(|it| {
        let it = it.trim();
        let quoted = |quote: char| {
            let inside = it.strip_prefix(quote).and_then(|it| it.strip_suffix(quote));
            inside.is_some_and(|it| !it.contains(['"', '\'']))
        };
        let plain = it.starts_with(|c: char| c.is_ascii_alphabetic())
            && it
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || " -_".contains(c))
            && !["inherit", "initial", "unset", "revert", "default"]
                .iter()
                .any(|word| it.contains(word))
            && !it
                .split(' ')
                .any(|it| it.starts_with(|c: char| c.is_ascii_digit() || c == '-'));
        quoted('"') || quoted('\'') || plain
    });
    (named && !odd && words.len() <= 4 && words.iter().all(|it| is_style_word(it))).then_some(found)
}

/// Un mot permis avant la taille.
fn is_style_word(word: &str) -> bool {
    const WORDS: &[&str] = &[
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
    WORDS.contains(&word) || word.parse::<u16>().is_ok_and(|it| (1..=1000).contains(&it))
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

/// Une longueur en pixels, `None` si on ne la comprend pas.
fn length(value: &str, em: f32, whole: f32) -> Option<f32> {
    let (number, unit) = number(value)?;
    let one = match unit {
        "px" => 1.0,
        "pt" => 4.0 / 3.0,
        "pc" | "rem" => 16.0,
        "in" => 96.0,
        "cm" => 37.8,
        "mm" => 3.78,
        "em" => em,
        "%" => whole / 100.0,
        // Sans unité, seul zéro est une longueur. Nulle dans une unité qui dépend de la police ou de la
        // fenêtre, elle l'est partout.
        "" | "ex" | "ch" | "vw" | "vh" if number == 0.0 => 0.0,
        _ => return None,
    };
    // Zéro fois une taille inconnue reste zéro.
    Some(if number == 0.0 { 0.0 } else { number * one })
}

/// Un nombre et ce qui le suit, comme CSS les découpe : `0.` et `1..5` n'en sont pas.
fn number(value: &str) -> Option<(f32, &str)> {
    let bytes = value.as_bytes();
    let digits = |from: usize| {
        let more = bytes.get(from..).unwrap_or_default();
        from + more.iter().take_while(|it| it.is_ascii_digit()).count()
    };
    let start = usize::from(value.starts_with(['+', '-']));
    let mut end = digits(start);
    let mut sound = end > start;
    if bytes.get(end) == Some(&b'.') {
        sound = digits(end + 1) > end + 1;
        end = digits(end + 1);
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let signed = matches!(bytes.get(end + 1), Some(b'+' | b'-'));
        let from = end + 1 + usize::from(signed);
        if digits(from) > from {
            end = digits(from);
        }
    }
    if !sound || end > 40 {
        return None;
    }
    let read = value[..end].parse::<f32>().ok()?;
    read.is_finite().then_some((read, &value[end..]))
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
        // Tout ce qui montre une autre adresse que la vraie la fait écrire.
        for (html, text) in [
            (
                "<a href='https://y.invalid/'>Voir &lt;https://x.invalid/&gt;</a>",
                "Voir <https://x.invalid/> <https://y.invalid/>",
            ),
            (
                "<a href='https://y.invalid/'>https://y.invalid/ ou https://x.invalid/</a>",
                "https://y.invalid/ ou https://x.invalid/ <https://y.invalid/>",
            ),
            (
                "<a href='https://y.invalid/'>https://y.invalid/ ou x.invalid</a>",
                "https://y.invalid/ ou x.invalid <https://y.invalid/>",
            ),
            (
                "<a href='http://x.invalid/'>https://x.invalid/</a>",
                "https://x.invalid/ <http://x.invalid/>",
            ),
            (
                "<a href='https://x.invalid/abc'>https://x.invalid/ABC</a>",
                "https://x.invalid/ABC <https://x.invalid/abc>",
            ),
            (
                "<a href='https://nom@x.invalid'>nom@x.invalid</a>",
                "nom@x.invalid <https://nom@x.invalid>",
            ),
            (
                "<a href='https://x.invalid/'>HTTPS://X.invalid</a>",
                "HTTPS://X.invalid",
            ),
            // Rien d'invisible, ni qui retourne la ligne : ni dans le lien, ni avant lui.
            (
                "<a href='https://x.invalid/&#8238;gro&#8203;&#8294;'>V&#8203;o&#8238;ir</a> &#8238;après",
                "Voir <https://x.invalid/%E2%80%AEgro%E2%80%8B%E2%81%A6> après",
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

    /// Le texte de ce lien, tel qu'un transfert le montre.
    fn forwarded(text: &str) -> String {
        read(&format!("<a href='https://x.invalid/'>{text}</a>"))
            .text
            .replace(" <https://x.invalid/>", "")
    }

    /// Le défaut : un transfert montrait trois personnes au lieu d'une famille.
    #[test]
    fn a_composed_emoji_survives_in_a_link() {
        for whole in [
            "👨\u{200d}👩\u{200d}👧",
            "🏳\u{fe0f}\u{200d}🌈",
            "👩🏽\u{200d}💻",
            "می\u{200c}خواهم",
        ] {
            assert_eq!(forwarded(whole), whole);
        }
    }

    /// Ailleurs, un liant ne sert qu'à cacher : dans un nom latin ou cyrillique, au bord, ou répété.
    #[test]
    fn a_joiner_without_use_still_leaves_a_link() {
        for (written, left) in [
            ("banque\u{200d}.invalid", "banque.invalid"),
            ("б\u{200d}анк", "банк"),
            ("ｂ\u{200d}ａ", "ｂａ"),
            ("ế\u{200d}ế", "ếế"),
            ("\u{200d}👨\u{200d}", "👨"),
            ("👨\u{200d}\u{200d}👧", "👨👧"),
            ("👨\u{200b}👧", "👨👧"),
            ("👨\u{200d}\u{202e}👧", "👨👧"),
        ] {
            assert_eq!(forwarded(written), left);
        }
    }

    #[test]
    fn a_joiner_never_makes_a_text_pass_for_the_address() {
        let same = "https://x.invalid/👨\u{200d}👧";
        let text = read(&format!("<a href='{same}'>{same}</a>")).text;
        assert!(
            text.ends_with("<https://x.invalid/👨%E2%80%8D👧>"),
            "{text}"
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
            "display:none;display:block!sottise",
            "font-size:12px;font:bold 0/1.2 'Arial', sans-serif",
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
            // Dans une ligne, un retrait ne fait rien, et une marge ne dit pas où tombe la suite.
            let blocks = ["text-indent", "margin", "padding"];
            if !blocks.iter().any(|it| style.starts_with(it)) {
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
            // Ce qu'on ne comprend pas se voit, même après une règle qui cachait.
            "font-size:0;font-size:3svw",
            "font-size:0;font-size:3dvh",
            "font-size:0;font-size:1ic",
            "font-size:0;font-size:14zz",
            "font-size:0;font-size:14 px",
            "font-size:0;font-size:revert-layer",
            "font-size:0;font-size:round(14px,1px)",
            "font-size:0;font-size:xvar(--a)",
            "font-size:0;font:oblique 10deg 14px a",
            "font-size:0;font:14px",
            "font-size:14px;font-size:0.",
            "font-size:14px;font-size:0zz",
            "font-size:14px;font-size:0 0",
            "font:14px a;font:bold bold 0 a",
            "font:14px a;font:0 3b",
            "font:14px a;font:0/-1 a",
            "opacity:0;opacity:abs(1)",
            "opacity:0;opacity:revert-layer",
            "opacity:1;opacity:0 0",
            "display:none;display:block flow",
            "display:none;display:inline flow-root",
            "display:none;display:sottise",
            "height:0;height:3svh;overflow:hidden",
            "height:0;overflow:hidden;overflow:sottise",
            // Un retrait ne dit où tombe une ligne que rangée à gauche, de gauche à droite.
            "text-indent:-9999px;text-align:right",
            "text-indent:-999px;text-align:center",
            "text-indent:-9999px;direction:rtl",
            "text-indent:-9999px;letter-spacing:60px",
            "text-indent:-9999px hanging",
            "text-indent:-300%",
            // Une boîte centrée, flottante ou dans une cellule peut commencer à mille pixels du bord.
            "margin:0 auto;text-indent:-999px",
            "margin-left:50%;text-indent:-999px",
            "float:right;text-indent:-999px",
            "margin-left:6000px;float:right",
            "margin-left:6000px;margin-left:3svw",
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
                "<table><tr><td width=1200></td><td style='text-indent:-999px'>vu</td></tr></table>",
                "vu",
            ),
            (
                "<div style='float:left;width:1200px'></div><p style='text-indent:-999px'>vu</p>",
                "vu",
            ),
            ("<p align=right style='text-indent:-9999px'>vu</p>", "vu"),
            ("<p dir=rtl style='text-indent:-9999px'>vu</p>", "vu"),
            (
                "<center><p style='text-indent:-9999px'>vu</p></center>",
                "vu",
            ),
            (
                "<center><p style='text-indent:-9999px;text-align:left'>caché</p></center>vu",
                "vu",
            ),
            (
                "<p style='text-indent:-999px'><span style='padding-left:1200px'>vu</span></p>",
                "vu",
            ),
            (
                "<table><tr><td style='margin-left:6000px'>vu</td></tr></table>",
                "vu",
            ),
            ("<p style='text-indent:-9999px'>א</p>", "א"),
            (
                "<p style='text-indent:-9999px'>Un <b>titre</b> <i>caché</i></p>vu",
                "vu",
            ),
        ] {
            assert_eq!(seen(html), text, "{html}");
        }
        let long = format!("<p style='text-indent:-999px'>{}vu</p>", "mot ".repeat(150));
        let long = seen(&long);
        assert!(long.ends_with("mot vu") && long.len() < 580, "{long}");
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
            ("<font size=x>", "vu"),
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
            // Une taille qu'on ne comprend pas n'est pas une petite taille.
            ("<img alt=x style='width:2em'>", "x"),
            ("<img alt=x height=10 style='height:auto'>", "x"),
            ("<img alt=x width=10%>", "x"),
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
