//! Ce qu'un document peut coûter, compté **avant** de l'assainir.
//!
//! `ammonia` construit l'arbre du message, et plusieurs règles de l'analyse HTML y sont
//! quadratiques : fermer un `<p>` relit toute la pile des éléments ouverts, un élément mal placé
//! dans un tableau cherche ce tableau parmi tous ses frères, un attribut est comparé à tous ceux de
//! sa balise, une mise en forme à toutes celles qui sont encore ouvertes. Un demi-mégaoctet de
//! `<div>` prenait plus de vingt secondes, et l'assainissement avait lieu **sous le verrou de la
//! boîte** : un seul mail figeait toutes les autres lectures. Il en est sorti depuis, et les bornes
//! restent : celui qui ouvre le message l'attend toujours.
//!
//! ## Le même analyseur, sans l'arbre, et qui s'arrête
//!
//! Un compteur de balises écrit à la main se trompe dans un sens ou dans l'autre : il refuse les
//! `<p>` et les `<li>` jamais fermés, qui sont corrects, ou il croit une fermeture que l'analyseur
//! ignore. On fait donc tourner `html5ever` — celui dont `ammonia` se sert, donc rien de neuf dans
//! l'arbre des dépendances — sur le document donné par petits morceaux, dans un arbre réduit aux
//! liens de parenté, et on s'arrête au premier dépassement. Le coût n'est borné que pour ce que les
//! bornes comptent : une règle coûteuse de l'analyseur doit y avoir sa ligne, et sa forme dans le
//! test `every_quadratic_shape_is_refused_when_large_and_accepted_when_small`.
//!
//! Relevé sur vingt-cinq messages réels très mis en page, le 2026-12-22 : 84 niveaux, 1 343
//! éléments et 4 510 morceaux de texte au plus. Les bornes laissent six fois la profondeur, et
//! soixante-quinze fois le reste.
//!
//! Au-delà, [`as_text`] rend le message en texte, avec une phrase qui le dit.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use html5ever::buffer_queue::BufferQueue;
use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
};
use html5ever::tree_builder::{
    ElementFlags, NodeOrText, QuirksMode, Tracer, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{Attribute, ExpandedName, LocalName, QualName, TokenizerResult, local_name, ns};

/// La taille du HTML brut. Le corps rendu est de toute façon coupé à deux mégaoctets.
const MAX_SOURCE: usize = 8 * 1024 * 1024;

/// La profondeur d'éléments. C'est la limite que se donnent les navigateurs.
const MAX_DEPTH: usize = 512;

/// Le nombre d'éléments.
const MAX_ELEMENTS: usize = 100_000;

/// Le nombre de morceaux de texte : une entité, ou un `<` isolé, en fait un à elle seule.
const MAX_TEXTS: usize = 500_000;

/// Ce que l'analyseur recopie : une mise en forme restée ouverte est refaite dans chaque bloc, avec
/// ses attributs. Une première copie de tout le document y tient toujours.
const MAX_COPIED: usize = 2 * MAX_SOURCE;

/// Le nombre de comparaisons que coûtent les règles quadratiques : attributs d'une même balise,
/// frères d'un élément qu'on déplace, mises en forme encore ouvertes. Atteint par dix mille attributs sur une seule balise.
const MAX_WORK: usize = 50_000_000;

/// Ce que coûte un attribut recopié, en comparaisons.
const PER_COPY: usize = 16;

/// Le temps laissé au compte lui-même : ce qui rattrape une règle coûteuse que personne n'a comptée.
/// Un message ordinaire se compte en millisecondes.
///
/// En temps **processeur** : en temps mural, une machine occupée ailleurs rendait en texte un message
/// que rien ne condamnait.
const MAX_TIME: Duration = Duration::from_secs(5);

/// Un morceau donné à l'analyseur : ce qui peut encore être lu une fois une borne dépassée.
const PIECE: usize = 1024;

/// Le texte rendu à la place d'un document refusé, et son nombre de lignes.
const MAX_TEXT: usize = 1024 * 1024;
const MAX_LINES: usize = 20_000;

/// Vrai si le document peut être assaini en un temps borné. Sinon [`crate::clean`] n'en garde que le
/// texte.
#[must_use]
pub fn within(html: &str) -> bool {
    html.len() <= MAX_SOURCE && measure(html).within()
}

/// Ce qu'un document coûte. Au-delà d'une borne, la lecture s'est arrêtée : les nombres disent
/// alors laquelle est franchie, pas le total.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Cost {
    depth: usize,
    elements: usize,
    texts: usize,
    copied: usize,
    work: usize,
    late: bool,
}

impl Cost {
    const fn within(self) -> bool {
        self.depth <= MAX_DEPTH
            && self.elements <= MAX_ELEMENTS
            && self.texts <= MAX_TEXTS
            && self.copied <= MAX_COPIED
            && self.work <= MAX_WORK
            && !self.late
    }
}

fn measure(html: &str) -> Cost {
    measure_for(html, MAX_TIME)
}

/// Vrai si ce fil a **travaillé** trop longtemps. Le temps mural est toujours le plus long des deux : il
/// ne tranche que si le système ne donne pas l'autre, qui vaut alors le plus grand.
fn is_late(worked: Duration, waited: Duration, time: Duration) -> bool {
    worked >= time && waited >= time
}

fn measure_for(html: &str, time: Duration) -> Cost {
    let (worked, waited) = (mailbound::ThreadClock::start(), Instant::now());
    let late = || is_late(worked.elapsed(), waited.elapsed(), time);
    let sink = Skeleton::default();
    // Le même contexte qu'`ammonia` : un fragment dans un `<div>`.
    let context = sink.create_element(
        QualName::new(None, ns!(html), local_name!("div")),
        Vec::new(),
        ElementFlags::default(),
    );
    let builder = TreeBuilder::new_for_fragment(sink, context, None, TreeBuilderOpts::default());
    let tokenizer = Tokenizer::new(
        Watched {
            builder,
            spoke: Cell::new(false),
        },
        TokenizerOpts::default(),
    );
    let input = BufferQueue::default();
    let mut attributes = Attributes::default();

    let feed = |text: &str| {
        tokenizer.sink.spoke.set(false);
        input.push_back(StrTendril::from_slice(text));
        while !matches!(tokenizer.feed(&input), TokenizerResult::Done) {}
        tokenizer.sink.spoke.get()
    };

    for piece in Pieces(html) {
        // Le `<` d'abord, seul : il fait rendre ce que l'analyseur retenait du texte d'avant, et une
        // balise se lit alors depuis son début.
        let (opening, rest) = piece.split_at(usize::from(piece.starts_with('<')));
        if !opening.is_empty() && feed(opening) {
            attributes = Attributes::default();
        }
        let spoke = feed(rest);

        // Une balise ne parle qu'à sa fin. Tant que rien n'est sorti, on est dedans, et ses
        // attributs se comptent ici.
        attributes.read(piece);
        let mut cost = tokenizer.sink.builder.sink.cost.get();
        let pending = attributes.count * attributes.count / 2;
        if spoke {
            cost.work = cost.work.saturating_add(pending);
            tokenizer.sink.builder.sink.cost.set(cost);
            attributes = Attributes::default();
        } else {
            cost.work = cost.work.saturating_add(pending);
        }
        cost.late = late();
        if !cost.within() {
            return cost;
        }
    }
    // La fin du document coûte aussi : dans un tableau, l'analyseur garde le texte de côté, et ne le
    // pose qu'à la balise suivante ou ici.
    tokenizer.end();
    let mut cost = tokenizer.sink.builder.sink.cost.get();
    cost.late = late();
    cost
}

/// Découpe en morceaux d'au plus [`PIECE`] octets, chacun commençant au plus tard à un `<` : une
/// balise commence donc toujours en tête de morceau.
struct Pieces<'a>(&'a str);

impl<'a> Iterator for Pieces<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let bytes = self.0.as_bytes();
        if bytes.is_empty() {
            return None;
        }
        let limit = bytes.len().min(PIECE);
        let mut end = bytes[1..limit]
            .iter()
            .position(|byte| *byte == b'<')
            .map_or(limit, |at| at + 1);
        while !self.0.is_char_boundary(end) {
            end += 1;
        }
        let (piece, rest) = self.0.split_at(end);
        self.0 = rest;
        Some(piece)
    }
}

/// Compte les attributs de la balise en cours, en suivant les états de l'analyse HTML.
#[derive(Default)]
struct Attributes {
    state: InTag,
    count: usize,
}

#[derive(Default, Clone, Copy)]
enum InTag {
    /// Un commentaire, du texte, la suite d'une balise finie : rien à compter.
    #[default]
    Elsewhere,
    /// Après un `<`.
    Start,
    /// Le nom de la balise.
    Name,
    BeforeAttribute,
    Attribute,
    AfterAttribute,
    BeforeValue,
    Bare,
    Quoted(u8),
}

impl Attributes {
    fn read(&mut self, piece: &str) {
        // Une fermeture vide, `</>`, ne fait rien dire à l'analyseur : une balise peut la suivre.
        if matches!(self.state, InTag::Elsewhere) && piece.starts_with('<') {
            self.state = InTag::Start;
            self.count = 0;
        }
        for &byte in piece.as_bytes() {
            let blank = byte.is_ascii_whitespace();
            self.state = match (self.state, byte) {
                (InTag::Start, b'<' | b'/') => InTag::Start,
                (InTag::Start, _) if byte.is_ascii_alphabetic() => InTag::Name,
                (InTag::Start | InTag::Elsewhere, _) => InTag::Elsewhere,
                (InTag::Quoted(quote), _) if byte == quote => InTag::BeforeAttribute,
                (InTag::Quoted(quote), _) => InTag::Quoted(quote),
                (_, b'>') => InTag::Elsewhere,
                (InTag::Name | InTag::Attribute | InTag::AfterAttribute, b'/') => {
                    InTag::BeforeAttribute
                }
                (InTag::Attribute | InTag::AfterAttribute, b'=') => InTag::BeforeValue,
                (InTag::Name | InTag::Bare, _) if blank => InTag::BeforeAttribute,
                (InTag::Attribute, _) if blank => InTag::AfterAttribute,
                (InTag::BeforeValue, b'"' | b'\'') => InTag::Quoted(byte),
                (InTag::BeforeValue, _) if !blank => InTag::Bare,
                (InTag::BeforeAttribute, b'/') => InTag::BeforeAttribute,
                (InTag::BeforeAttribute | InTag::AfterAttribute, _) if !blank => {
                    self.count += 1;
                    InTag::Attribute
                }
                (state, _) => state,
            };
        }
    }
}

/// L'analyseur, écouté : a-t-il rendu quelque chose depuis le dernier morceau ?
struct Watched {
    builder: TreeBuilder<Rc<Node>, Skeleton>,
    spoke: Cell<bool>,
}

impl TokenSink for Watched {
    type Handle = Rc<Node>;

    fn process_token(&self, token: Token, line: u64) -> TokenSinkResult<Rc<Node>> {
        // Une erreur se signale au milieu d'une balise : elle ne dit pas que la balise est finie.
        if !matches!(token, Token::ParseError(_)) {
            self.spoke.set(true);
        }
        if matches!(token, Token::CharacterTokens(_) | Token::NullCharacterToken) {
            let mut cost = self.builder.sink.cost.get();
            cost.texts += 1;
            self.builder.sink.cost.set(cost);
        }
        if !matches!(token, Token::ParseError(_)) {
            self.count_open_ones(&token);
        }
        self.builder.process_token(token, line)
    }

    fn end(&self) {
        self.builder.end();
    }

    fn adjusted_current_node_present_but_not_in_html_namespace(&self) -> bool {
        self.builder
            .adjusted_current_node_present_but_not_in_html_namespace()
    }
}

impl Watched {
    /// Ce que coûte ce qui est resté ouvert.
    ///
    /// Tout ce que l'analyseur reçoit peut lui faire relire la pile. Une mise en forme, en plus, est
    /// comparée à son ouverture à toutes celles qui sont ouvertes, et les attributs des deux sont
    /// recopiés puis triés quand le nom est le même ; à sa fermeture, la dernière de ce nom est
    /// recopiée, **même quand l'analyseur ignore ensuite la fermeture**.
    ///
    /// La liste est lue chez l'analyseur : un compte tenu à part croirait une fermeture qu'il
    /// ignore. La pile des éléments ouverts passe avec elle, donc le compte est au plus doublé.
    fn count_open_ones(&self, token: &Token) {
        let open = OpenOnes {
            formatting: match token {
                Token::TagToken(tag) if is_formatting(&tag.name) => Some(tag),
                _ => None,
            },
            work: Cell::new(0),
            largest: Cell::new(0),
        };
        self.builder.trace_handles(&open);
        let copied = open.largest.get().saturating_mul(PER_COPY);
        self.builder
            .sink
            .work(open.work.get().saturating_add(copied));
    }
}

struct OpenOnes<'a> {
    formatting: Option<&'a Tag>,
    work: Cell<usize>,
    /// Le plus grand nombre d'attributs d'une mise en forme de ce nom.
    largest: Cell<usize>,
}

impl Tracer for OpenOnes<'_> {
    type Handle = Rc<Node>;

    fn trace_handle(&self, node: &Rc<Node>) {
        let mut work = 1;
        if let Some(tag) = self.formatting
            && node.name.local == tag.name
        {
            let attributes = node.attributes.get();
            self.largest.set(self.largest.get().max(attributes));
            if tag.kind == TagKind::StartTag {
                work += PER_COPY / 2 * (tag.attrs.len() + attributes);
            }
        }
        self.work.set(self.work.get().saturating_add(work));
    }
}

/// Les balises dont l'analyseur retient la mise en forme.
fn is_formatting(name: &LocalName) -> bool {
    const NAMES: &[&str] = &[
        "a", "b", "big", "code", "em", "font", "i", "nobr", "s", "small", "strike", "strong", "tt",
        "u",
    ];
    NAMES.contains(&&**name)
}

/// Un élément réduit à son nom et à sa place.
struct Node {
    name: QualName,
    parent: RefCell<Weak<Node>>,
    children: RefCell<Vec<Rc<Node>>>,
    /// Les textes ne sont pas des nœuds ici, mais ils comptent parmi les frères.
    texts: Cell<usize>,
    text_last: Cell<bool>,
    attributes: Cell<usize>,
    /// Le contenu d'un `<template>`, qui est un arbre à part.
    contents: RefCell<Option<Rc<Node>>>,
}

impl Node {
    fn new(name: QualName, attributes: usize) -> Rc<Self> {
        Rc::new(Self {
            name,
            parent: RefCell::default(),
            children: RefCell::default(),
            texts: Cell::new(0),
            text_last: Cell::new(false),
            attributes: Cell::new(attributes),
            contents: RefCell::default(),
        })
    }

    fn anonymous() -> Rc<Self> {
        Self::new(QualName::new(None, ns!(), local_name!("")), 0)
    }

    fn siblings(&self) -> usize {
        self.children.borrow().len() + self.texts.get()
    }

    fn parent(&self) -> Option<Rc<Self>> {
        self.parent.borrow().upgrade()
    }

    /// La profondeur, comptée jusqu'à la borne et pas au-delà.
    fn depth(self: &Rc<Self>) -> usize {
        std::iter::successors(Some(Rc::clone(self)), |node| node.parent())
            .take(MAX_DEPTH + 1)
            .count()
    }
}

/// L'arbre sans son contenu, et ce qu'il a coûté.
struct Skeleton {
    document: Rc<Node>,
    cost: Cell<Cost>,
}

impl Default for Skeleton {
    fn default() -> Self {
        Self {
            document: Node::anonymous(),
            cost: Cell::default(),
        }
    }
}

impl Skeleton {
    fn work(&self, more: usize) {
        let mut cost = self.cost.get();
        cost.work = cost.work.saturating_add(more);
        self.cost.set(cost);
    }

    fn attach(&self, parent: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        match child {
            NodeOrText::AppendNode(node) => {
                *node.parent.borrow_mut() = Rc::downgrade(parent);
                parent.text_last.set(false);
                parent.children.borrow_mut().push(Rc::clone(&node));
                let mut cost = self.cost.get();
                cost.depth = cost.depth.max(node.depth());
                self.cost.set(cost);
            }
            // Deux textes qui se suivent n'en font qu'un.
            NodeOrText::AppendText(_) => {
                if !parent.text_last.replace(true) {
                    parent.texts.set(parent.texts.get() + 1);
                }
            }
        }
    }
}

impl TreeSink for Skeleton {
    type Handle = Rc<Node>;
    type Output = ();
    type ElemName<'a> = ExpandedName<'a>;

    fn finish(self) {}

    fn parse_error(&self, _message: Cow<'static, str>) {}

    fn get_document(&self) -> Rc<Node> {
        Rc::clone(&self.document)
    }

    fn elem_name<'a>(&'a self, target: &'a Rc<Node>) -> ExpandedName<'a> {
        target.name.expanded()
    }

    fn create_element(
        &self,
        name: QualName,
        attributes: Vec<Attribute>,
        flags: ElementFlags,
    ) -> Rc<Node> {
        let mut cost = self.cost.get();
        cost.elements += 1;
        cost.work = cost
            .work
            .saturating_add(attributes.len().saturating_mul(PER_COPY));
        cost.copied = attributes
            .iter()
            .fold(cost.copied, |sum, it| sum.saturating_add(it.value.len()));
        self.cost.set(cost);
        let node = Node::new(name, attributes.len());
        if flags.template {
            let contents = Node::anonymous();
            *contents.parent.borrow_mut() = Rc::downgrade(&node);
            *node.contents.borrow_mut() = Some(contents);
        }
        node
    }

    fn create_comment(&self, _text: StrTendril) -> Rc<Node> {
        // Un nœud comme un autre, dans l'arbre de l'assainisseur.
        let mut cost = self.cost.get();
        cost.elements += 1;
        self.cost.set(cost);
        Node::anonymous()
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Rc<Node> {
        Node::anonymous()
    }

    fn append(&self, parent: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        self.attach(parent, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Rc<Node>,
        previous: &Rc<Node>,
        child: NodeOrText<Rc<Node>>,
    ) {
        if element.parent().is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.attach(previous, child);
        }
    }

    fn append_doctype_to_document(&self, _: StrTendril, _: StrTendril, _: StrTendril) {}

    fn get_template_contents(&self, target: &Rc<Node>) -> Rc<Node> {
        target
            .contents
            .borrow()
            .as_ref()
            .map_or_else(|| Rc::clone(target), Rc::clone)
    }

    fn same_node(&self, x: &Rc<Node>, y: &Rc<Node>) -> bool {
        Rc::ptr_eq(x, y)
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Rc<Node>, child: NodeOrText<Rc<Node>>) {
        if let NodeOrText::AppendNode(node) = &child {
            self.remove_from_parent(node);
        }
        let Some(parent) = sibling.parent() else {
            return;
        };
        // La place exacte n'importe pas ici ; l'assainisseur, lui, la cherche.
        self.work(parent.siblings());
        self.attach(&parent, child);
    }

    fn add_attrs_if_missing(&self, target: &Rc<Node>, attributes: Vec<Attribute>) {
        // Un ensemble des attributs déjà là est refait à chaque fois : bien plus qu'une comparaison.
        target
            .attributes
            .set(target.attributes.get() + attributes.len());
        self.work(target.attributes.get() * 32);
    }

    fn remove_from_parent(&self, target: &Rc<Node>) {
        let Some(parent) = target.parent() else {
            return;
        };
        self.work(parent.siblings());
        let mut children = parent.children.borrow_mut();
        if let Some(at) = children.iter().rposition(|it| Rc::ptr_eq(it, target)) {
            children.swap_remove(at);
        }
        *target.parent.borrow_mut() = Weak::new();
    }

    fn reparent_children(&self, node: &Rc<Node>, new_parent: &Rc<Node>) {
        self.work(node.siblings());
        let children = std::mem::take(&mut *node.children.borrow_mut());
        for child in &children {
            *child.parent.borrow_mut() = Rc::downgrade(new_parent);
        }
        new_parent.children.borrow_mut().extend(children);
        new_parent
            .texts
            .set(new_parent.texts.get() + node.texts.take());
    }
}

/// Le message en texte, quand sa mise en forme est refusée : une phrase, puis ce qui se lit, une
/// ligne par bloc. C'est du HTML échappé, à assainir comme le reste.
pub(crate) fn as_text(html: &str) -> String {
    // Marque la place des blocs, que l'aplatissement perd : son entrée n'a que des espaces.
    const MARK: char = '\u{1}';
    let mut marked = String::with_capacity(html.len() + html.len() / 8);
    for (rank, piece) in html.split('<').enumerate() {
        if rank > 0 {
            if starts_a_block(piece) {
                marked.push(MARK);
            }
            marked.push('<');
        }
        marked.push_str(piece);
    }

    let mut text = crate::text::to_text(&marked);
    let whole = text.len();
    let mut cut = MAX_TEXT.min(whole);
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);

    let mut lines = text.split(MARK).map(str::trim).filter(|it| !it.is_empty());
    let kept: Vec<&str> = lines.by_ref().take(MAX_LINES).collect();
    let shortened = cut < whole || lines.next().is_some();
    let notice = if shortened {
        "Ce message est trop complexe pour être mis en forme. En voici le début, en texte."
    } else {
        "Ce message est trop complexe pour être mis en forme. En voici le texte."
    };
    format!(
        "<p><strong>{notice}</strong></p>{}",
        crate::plain::to_html(&kept.join("\n"))
    )
}

/// Vrai si ce qui suit un `<` ouvre ou ferme un bloc.
fn starts_a_block(piece: &str) -> bool {
    const BLOCKS: &[&str] = &[
        "p",
        "div",
        "br",
        "tr",
        "li",
        "table",
        "blockquote",
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "hr",
        "pre",
        "dt",
        "dd",
    ];
    let name = piece.strip_prefix('/').unwrap_or(piece);
    let end = name
        .bytes()
        .position(|byte| !byte.is_ascii_alphanumeric())
        .unwrap_or(name.len());
    BLOCKS
        .iter()
        .any(|block| name[..end].eq_ignore_ascii_case(block))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::sanitize::{Policy, clean};

    /// Un courrier ordinaire, y compris ce qu'un compteur de balises naïf refuserait : des `<p>`
    /// et des `<li>` jamais fermés, une longue chaîne de réponses, un grand tableau.
    #[test]
    fn ordinary_mail_is_far_below_the_bounds() {
        // Le document, la racine, un `<li>` et son `<p>`.
        assert_eq!(measure(&"<p>un<li>deux<br>".repeat(5_000)).depth, 4);
        let thread = format!(
            "{}fond{}",
            "<div><blockquote><div>".repeat(60),
            "</div></blockquote></div>".repeat(60)
        );
        let cost = measure(&thread);
        assert_eq!((cost.depth, cost.elements), (182, 182));
        let table = "<tr><td>a</td><td>b</td></tr>".repeat(20_000);
        // Par son compte, pas par le temps : une machine chargée ne rend pas ce tableau complexe.
        let cost = measure_for(&format!("<table>{table}</table>"), Duration::MAX);
        assert!(cost.within(), "{cost:?}");
        assert!(
            !clean(&thread, Policy::default())
                .html
                .contains("trop complexe")
        );
    }

    /// Chaque forme connue d'un coût quadratique, et le refus attendu. Le contrôle négatif est la
    /// moitié petite : la même forme, ordinaire, passe.
    #[test]
    fn every_quadratic_shape_is_refused_when_large_and_accepted_when_small() {
        let many = |unit: &'static str| move |n: usize| unit.repeat(n);
        let numbered = |before: &'static str, unit: fn(usize) -> String, after: &'static str| {
            move |n: usize| format!("{before}{}{after}", (0..n).map(unit).collect::<String>())
        };
        type Shape = Box<dyn Fn(usize) -> String>;
        let shapes: Vec<(&str, Shape)> = vec![
            ("div", Box::new(many("<div>"))),
            ("listes", Box::new(many("<ul><li>"))),
            ("tableaux", Box::new(many("<table><tr><td>"))),
            ("templates", Box::new(many("<template>"))),
            ("svg", Box::new(many("<svg><g>"))),
            // Une fermeture que l'analyseur ignore : un compteur naïf la croirait.
            ("fausses fermetures", Box::new(many("<div><table></div>"))),
            (
                "attributs",
                Box::new(numbered("<p ", |i| format!("a{i} "), ">x")),
            ),
            (
                "attributs jamais finis",
                Box::new(numbered("<p ", |i| format!("a{i}=\"<\""), "")),
            ),
            (
                "attributs d'une fermeture",
                Box::new(numbered("</p ", |i| format!("a{i}/"), ">x")),
            ),
            // Rien n'est rendu pour `</>`, et l'esperluette n'est rendue qu'une fois la balise ouverte.
            (
                "attributs après une fermeture vide",
                Box::new(numbered("</><p ", |i| format!("a{i} "), ">x")),
            ),
            (
                "attributs après une entité",
                Box::new(numbered("&am<p ", |i| format!("a{i} "), ">x")),
            ),
            (
                "attributs après un commentaire",
                Box::new(numbered("<!-- <y ' --><p ", |i| format!("a{i} "), ">x")),
            ),
            (
                "attributs de html",
                Box::new(numbered("", |i| format!("<html a{i}>"), "")),
            ),
            // Chaque élément est posé avant le tableau, parmi tous ceux qui y sont déjà.
            (
                "mal placés",
                Box::new(|n| format!("<table>{}", "<b>x</b>".repeat(n))),
            ),
            // Chaque paragraphe rouvre toutes les mises en forme restées ouvertes.
            (
                "mises en forme",
                Box::new(numbered("<p>", |i| format!("<font size={i}>x<p>"), "")),
            ),
            // Chaque ouverture est comparée à toutes les mises en forme encore ouvertes.
            (
                "mises en forme ouvertes",
                Box::new(|n| open_fonts(n.min(480), 100) + &"<font></font>".repeat(n)),
            ),
            (
                "mises en forme ouvertes, sans attribut",
                Box::new(|n| open_fonts(n.min(480), 1) + &"<font a></font>".repeat(n)),
            ),
            // Dans un tableau, la fermeture est ignorée, après une copie de la mise en forme.
            (
                "fermetures ignorées",
                Box::new(|n| open_fonts(1, n.min(5_000)) + "<table>" + &"</font>".repeat(n)),
            ),
            // La même, une cellule plus bas, et par un lien, qui ferme le précédent en s'ouvrant.
            (
                "liens ignorés",
                Box::new(|n| {
                    let link = open_fonts(1, n.min(5_000)).replace("font", "a");
                    link + "<table>" + &"</a>".repeat(n)
                }),
            ),
            // Une fermeture inconnue relit toute la pile, un texte aussi.
            (
                "fermetures inconnues",
                Box::new(|n| "<span>".repeat(n.min(480)) + &"</x>".repeat(n)),
            ),
            (
                "textes sous une pile",
                Box::new(|n| "<span>".repeat(n.min(480)) + &"&lt;".repeat(n)),
            ),
            ("commentaires", Box::new(many("<!---->"))),
            ("commentaires vides", Box::new(many("<!>"))),
            // Du texte mal placé, posé avant le tableau, un morceau à la fois.
            (
                "textes mal placés",
                Box::new(|n| format!("<table>{}", "x<tr>".repeat(n))),
            ),
            // Le même, posé d'un coup à la fin du document : aucune balise ne le suit.
            (
                "textes mal placés, à la fin",
                Box::new(|n| "<br>".repeat(n.min(99_000)) + "<table>x" + &"\n".repeat(n)),
            ),
            (
                "templates dans un tableau",
                Box::new(many("<table><template><tr>")),
            ),
            // Une seule mise en forme, ouverte dans un paragraphe : chacun des suivants la recopie avec
            // tous ses attributs.
            (
                "attributs recopiés",
                Box::new(|n| {
                    let font = open_fonts(1, n.min(5_000));
                    format!("<p>{font}{}", "<p>x".repeat(n.min(90_000)))
                }),
            ),
            (
                "valeur recopiée",
                Box::new(|n| {
                    let title = "x".repeat(n);
                    format!("<p><font title={title}>{}", "<p>x".repeat(n.min(90_000)))
                }),
            ),
            ("br", Box::new(many("<br>"))),
            ("entités", Box::new(many("&eacute;&amp;"))),
            ("chevrons", Box::new(many("<<<"))),
        ];
        for (name, shape) in shapes {
            assert!(within(&shape(20)), "{name}, ordinaire");
            let large = shape(300_000);
            let start = mailbound::ThreadClock::start();
            // Par son compte, pas par le temps : une machine lente ne doit pas cacher un oubli.
            let cost = measure_for(&large, Duration::MAX);
            assert!(!cost.within(), "{name}, {cost:?}");
            // Large, pour une machine chargée et une compilation sans optimisation.
            assert!(
                start.elapsed().as_secs() < 10,
                "{name}, {:?}",
                start.elapsed()
            );
        }
    }

    /// Les mots d'un texte se comptaient comme des attributs.
    #[test]
    fn dense_text_is_not_mistaken_for_attributes() {
        for before in ["<pre>", "<p>", "<style>", "<b>x</b>"] {
            let html = format!("{before}{}", "a b c d ".repeat(125_000));
            assert!(
                measure(&html).work < 10_000,
                "{before} {:?}",
                measure(&html)
            );
        }
    }

    /// Le temps compte aussi : c'est ce qui reste quand une forme échappe à tous les comptes.
    #[test]
    fn a_count_that_takes_too_long_is_a_refusal() {
        let html = "<p>x</p>".repeat(10);
        assert!(measure(&html).within());
        assert!(!measure_for(&html, Duration::ZERO).within());
    }

    #[test]
    fn a_busy_machine_does_not_refuse_a_message() {
        let seconds = Duration::from_secs;
        assert!(!is_late(seconds(1), seconds(60), MAX_TIME));
        assert!(is_late(seconds(6), seconds(60), MAX_TIME));
        // Un système qui ne donne pas le temps processeur : la borne murale reste.
        assert!(!is_late(Duration::MAX, seconds(1), MAX_TIME));
        assert!(is_late(Duration::MAX, seconds(6), MAX_TIME));
    }

    /// Des mises en forme ouvertes, dont aucun attribut n'a le nom d'un autre.
    fn open_fonts(depth: usize, attributes: usize) -> String {
        (0..depth)
            .map(|i| {
                let all: String = (0..attributes).map(|j| format!(" a{i}x{j}")).collect();
                format!("<font{all}>")
            })
            .collect()
    }

    /// Du courrier d'entreprise lourd mais ordinaire garde sa mise en page, loin des bornes.
    #[test]
    fn heavy_ordinary_mail_keeps_its_layout() {
        let cell = |i: usize| {
            format!(
                "<td align=left valign=top width=200 bgcolor=\"#ffffff\" \
                 style=\"padding:4px;font-family:Arial,sans-serif;font-size:13px;color:#333\">\
                 <font face=Arial size=2 color=\"#333333\"><b>Ligne {i}</b> \
                 <a href=\"https://exemple.fr/{i}\" style=\"color:#06c\"><u>voir</u></a></font></td>"
            )
        };
        let rows: String = (0..300).map(|i| format!("<tr>{}</tr>", cell(i))).collect();
        let layers = 12;
        let html = format!(
            "{}<table width=600>{rows}</table>{}",
            "<table width=100%><tr><td style=\"padding:0\"><font face=Arial>".repeat(layers),
            "</font></td></tr></table>".repeat(layers)
        );
        let cost = measure(&html);
        assert!(cost.work < MAX_WORK / 20, "{cost:?}");
        let out = clean(&html, Policy::default()).html;
        assert_eq!(out.matches("<a href").count(), 300);
        assert!(!out.contains("trop complexe"));
        // Dix mille mises en forme refermées : aucune ne reste ouverte, aucune ne se compare.
        let closed = "<font face=Arial size=2 color=red>x</font>".repeat(10_000);
        assert!(within(&closed), "{:?}", measure(&closed));
    }

    /// Une grande image embarquée n'a qu'un attribut, quoi que porte sa valeur.
    #[test]
    fn a_large_embedded_image_is_not_mistaken_for_attributes() {
        let image = format!(
            "<img src=\"data:image/png;base64,{}\">",
            "AB/+ =\r\n".repeat(200_000)
        );
        assert!(within(&image));
        assert!(!within(&"x".repeat(MAX_SOURCE + 1)));
    }

    /// Un message refusé se lit, le dit, et ne laisse rien passer de plus qu'un autre.
    #[test]
    fn a_refused_message_reads_as_text_and_says_so() {
        let html = format!(
            "<style>p{{color:red}}</style><p>Bonjour à tous</p><p>1 &lt; 2 &lt;script&gt;</p>\
             <img src=http://pisteur.fr/a.png><script>alert(1)</script>{}<p>Fin</p>",
            "<div>".repeat(100_000)
        );
        let cleaned = clean(
            &html,
            Policy {
                allow_remote_images: true,
                ..Policy::default()
            },
        );
        let blocks: Vec<String> = crate::blocks::blocks(&cleaned.html)
            .iter()
            .map(crate::blocks::Block::text)
            .collect();
        assert_eq!(
            blocks,
            [
                "Ce message est trop complexe pour être mis en forme. En voici le texte.",
                "Bonjour à tous",
                "1 < 2 <script>",
                "Fin"
            ]
        );
        assert!(!cleaned.html.contains("pisteur") && !cleaned.html.contains("<script"));
    }

    #[test]
    fn a_refused_message_is_cut_and_says_so() {
        let html = "<p>é".repeat(300_000);
        let cleaned = clean(&html, Policy::default()).html;
        assert!(cleaned.contains("En voici le début"));
        assert!(crate::blocks::blocks(&cleaned).len() <= MAX_LINES + 1);
        assert!(as_text(&"é".repeat(MAX_TEXT)).contains("En voici le début"));
    }
}
