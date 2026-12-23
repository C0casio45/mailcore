//! Les vieilles écritures du HTML que le moteur ignore ou lit mal, et que le courrier emploie tous
//! les jours : `align` sur un tableau ou une image, `border="1"`, `<caption>`, le bouton fait d'un
//! lien en ligne. Chacune est redite en CSS sur l'arbre. Seules une police et une couleur viennent du
//! message ; elles y étaient déjà, et le moteur les relit comme **une** valeur de propriété.

use std::collections::HashSet;

use blitz_dom::{BaseDocument, NodeId, local_name};

use crate::columns::{INLINE, places};
use crate::engine::{attribute, cells_of, declaration, declared_pixels, elements, same_borders};

/// Un bouton n'a pas plus de caractères que cela : au-delà, c'est une phrase surlignée, qui se coupe
/// en fin de ligne.
const BUTTON_CAP: usize = 60;

/// Ce que les marges intérieures et les bordures d'un bouton font au plus, tous côtés réunis. Une marge
/// infinie arrête le moteur dès que l'élément est une boîte : au-delà, il reste du texte en ligne.
const AROUND_CAP: f32 = 400.0;

/// Les espaces que les tabulations d'une page peuvent ajouter. Au-delà, une tabulation en vaut un :
/// sans plafond, un corps de tabulations pèserait huit fois ce que la borne d'entrée a accepté.
const TABS_CAP: usize = 100_000;

fn style(doc: &BaseDocument, id: NodeId) -> &str {
    doc.get_node(id)
        .and_then(|it| it.attr(local_name!("style")))
        .unwrap_or_default()
}

fn tag(doc: &BaseDocument, id: NodeId) -> &str {
    doc.get_node(id)
        .and_then(|it| it.element_data())
        .map_or("", |it| &*it.name.local)
}

fn says(style: &str, name: &str) -> bool {
    declaration(style, name).is_some()
}

fn apply(doc: &mut BaseDocument, changes: Vec<(NodeId, &'static str, String)>) {
    let mut mutator = doc.mutate();
    for (id, name, value) in changes {
        mutator.set_style_property(id, name, &value);
    }
}

/// `align` : un tableau centré l'est par ses marges, une image à gauche ou à droite flotte, et la
/// casse ne compte pas. Le moteur n'y voit que l'alignement du texte.
pub(crate) fn align(doc: &mut BaseDocument) {
    let mut changes = Vec::new();
    let mut spelled = Vec::new();
    let mut cleared = Vec::new();
    for id in elements(doc, |_| true) {
        let Some(raw) = doc
            .get_node(id)
            .and_then(|it| it.attr(local_name!("align")))
        else {
            continue;
        };
        let value = match &*raw.trim().to_ascii_lowercase() {
            "left" => "left",
            "right" => "right",
            "center" | "middle" => "center",
            _ => continue,
        };
        let (tag, style) = (tag(doc, id), style(doc, id));
        match (tag, value) {
            ("table", "center") => {
                cleared.push(id);
                if !says(style, "margin") {
                    for side in ["margin-left", "margin-right"] {
                        if !says(style, side) {
                            changes.push((id, side, "auto".to_owned()));
                        }
                    }
                }
            }
            ("table" | "img", "left" | "right") => {
                cleared.push(id);
                if !says(style, "float") {
                    changes.push((id, "float", value.to_owned()));
                }
            }
            ("img", _) => {}
            _ if raw != value => spelled.push((id, value)),
            _ => {}
        }
    }
    let mut mutator = doc.mutate();
    for id in cleared {
        mutator.clear_attribute(id, attribute(local_name!("align")));
    }
    for (id, value) in spelled {
        mutator.set_attribute(id, attribute(local_name!("align")), value);
    }
    drop(mutator);
    apply(doc, changes);
}

const SIDES: [[&str; 4]; 4] = [
    [
        "border-top",
        "border-top-width",
        "border-top-style",
        "border-top-color",
    ],
    [
        "border-right",
        "border-right-width",
        "border-right-style",
        "border-right-color",
    ],
    [
        "border-bottom",
        "border-bottom-width",
        "border-bottom-style",
        "border-bottom-color",
    ],
    [
        "border-left",
        "border-left-width",
        "border-left-style",
        "border-left-color",
    ],
];

/// `border="1"` : un trait autour du tableau et de chacune de ses cellules, sauf où le style parle.
/// Les deux gris sont ceux du relief que dessinent les navigateurs, que le moteur ne sait pas peindre.
pub(crate) fn borders(doc: &mut BaseDocument) {
    const DARK: &str = "#545454";
    const LIGHT: &str = "#a8a8a8";
    let mut changes = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let Some(raw) = doc
            .get_node(table)
            .and_then(|it| it.attr(local_name!("border")))
        else {
            continue;
        };
        let raw = raw.trim();
        let end = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
        // Une valeur qui n'est pas un nombre vaut un, comme partout.
        let width = raw[..end].parse::<u32>().unwrap_or(1).min(100);
        if width == 0 {
            continue;
        }
        let collapsed =
            declaration(style(doc, table), "border-collapse").is_some_and(|it| it == "collapse");
        // Fusionnée, la grille prend la couleur que dit le tableau.
        let grid =
            declaration(style(doc, table), "border-color").unwrap_or_else(|| DARK.to_owned());
        let mut draw = |id: NodeId, width: u32, first: &str, last: &str| {
            let style = style(doc, id);
            let free = !style.to_ascii_lowercase().contains("border");
            for (at, side) in SIDES.iter().enumerate() {
                let color = match at {
                    _ if collapsed => &*grid,
                    0 | 3 => first,
                    _ => last,
                };
                let values = [format!("{width}px"), "solid".to_owned(), color.to_owned()];
                let whole = ["border-width", "border-style", "border-color"];
                for ((name, whole), value) in side[1..].iter().zip(whole).zip(values) {
                    let said = |name| says(style, name);
                    if free || !(said("border") || said(side[0]) || said(whole) || said(name)) {
                        changes.push((id, *name, value));
                    }
                }
            }
        };
        draw(table, width, LIGHT, DARK);
        for cell in cells_of(doc, table) {
            draw(cell, 1, DARK, LIGHT);
        }
    }
    apply(doc, changes);
}

/// Sort les légendes de leur tableau, que le moteur ne met pas en page : leur texte était **perdu**.
/// Rend chaque légende et son tableau, pour [`fit_captions`].
pub(crate) fn captions(doc: &mut BaseDocument) -> Vec<(NodeId, NodeId)> {
    let mut found = Vec::new();
    for id in elements(doc, |name| name == "caption") {
        let Some(table) = doc.get_node(id).and_then(|it| it.parent) else {
            continue;
        };
        let Some(parent) = doc.get_node(table).and_then(|it| it.parent) else {
            continue;
        };
        if tag(doc, table) != "table" {
            continue;
        }
        let below = declaration(style(doc, id), "caption-side").is_some_and(|it| it == "bottom")
            || doc
                .get_node(id)
                .and_then(|it| it.attr(local_name!("align")))
                .is_some_and(|it| it.eq_ignore_ascii_case("bottom"));
        let next = doc.get_node(parent).and_then(|it| {
            let at = it.children.iter().position(|it| *it == table)?;
            it.children.get(at + 1).copied()
        });
        let hidden = declaration(style(doc, id), "display").is_some_and(|it| it == "none");
        found.push((
            id,
            table,
            parent,
            if below { next } else { Some(table) },
            hidden,
        ));
    }
    let mut mutator = doc.mutate();
    for (id, _, parent, before, hidden) in &found {
        match before {
            Some(before) => mutator.insert_nodes_before(*before, &[*id]),
            None => mutator.append_children(*parent, &[*id]),
        }
        if !hidden {
            mutator.set_style_property(*id, "display", "block");
        }
    }
    drop(mutator);
    found.into_iter().map(|it| (it.0, it.1)).collect()
}

/// Donne à chaque légende la largeur et la place de son tableau, une fois celui-ci mis en page.
pub(crate) fn fit_captions(doc: &mut BaseDocument, captions: &[(NodeId, NodeId)]) {
    let mut changes = Vec::new();
    for &(caption, table) in captions {
        let (Some(own), Some(of)) = (
            doc.get_client_bounding_rect(caption),
            doc.get_client_bounding_rect(table),
        ) else {
            continue;
        };
        if of.width > 0.0 {
            changes.push((caption, "box-sizing", "border-box".to_owned()));
            changes.push((caption, "width", format!("{:.2}px", of.width)));
            changes.push((caption, "margin-left", format!("{:.2}px", of.x - own.x)));
        }
    }
    apply(doc, changes);
}

/// Vrai pour un élément en ligne, que rien n'a sorti de la ligne.
fn is_inline(doc: &BaseDocument, id: NodeId) -> bool {
    let style = style(doc, id);
    INLINE.contains(&tag(doc, id))
        && declaration(style, "display").is_none_or(|it| it == "inline")
        && declaration(style, "float").is_none_or(|it| it == "none")
}

/// Le fond d'un élément en ligne passe à ceux qu'il contient. Le moteur ne peint que celui du plus
/// proche du texte : `<a style="background…;color:#fff"><b>Payer</b></a>` donnait du blanc sur blanc.
pub(crate) fn inline_backgrounds(doc: &mut BaseDocument, set_aside: &HashSet<NodeId>) {
    let mut changes = Vec::new();
    // Du plus haut au plus bas : le fond hérité, tant qu'un autre ne le remplace pas.
    let mut stack: Vec<(NodeId, Option<String>)> = vec![(doc.root_node().id, None)];
    while let Some((id, inherited)) = stack.pop() {
        let mut background = None;
        if !set_aside.contains(&id) && is_inline(doc, id) {
            let own = declaration(style(doc, id), "background-color")
                .filter(|it| it != "transparent" && it != "inherit" && it != "initial");
            if own.is_none()
                && let Some(color) = &inherited
            {
                changes.push((id, "background-color", color.clone()));
            }
            background = own.or(inherited);
        }
        if let Some(node) = doc.get_node(id) {
            stack.extend(node.children.iter().map(|&it| (it, background.clone())));
        }
    }
    apply(doc, changes);
}

/// Un bouton fait d'un élément en ligne — un fond ou un trait, une marge intérieure — devient une
/// boîte : le moteur ne réserve ni ne peint la marge intérieure d'un élément en ligne. Des marges
/// négatives, calculées ici, lui gardent la hauteur de ligne qu'il avait.
pub(crate) fn inline_buttons(doc: &mut BaseDocument, set_aside: &HashSet<NodeId>) {
    let mut changes = Vec::new();
    let mut within: HashSet<NodeId> = HashSet::new();
    for id in elements(doc, |name| INLINE.contains(&name)) {
        let parent = doc.get_node(id).and_then(|it| it.parent);
        if parent.is_some_and(|it| within.contains(&it)) {
            within.insert(id);
            continue;
        }
        if set_aside.contains(&id) || !is_inline(doc, id) {
            continue;
        }
        let style = style(doc, id);
        let padding = |side: usize| {
            let name = [
                "padding-top",
                "padding-bottom",
                "padding-left",
                "padding-right",
            ][side];
            if says(style, name) {
                return declared_pixels(style, name, None).unwrap_or(0.0);
            }
            let Some(all) = declaration(style, "padding") else {
                return 0.0;
            };
            let parts: Vec<&str> = all.split_ascii_whitespace().collect();
            let at = match (side, parts.len()) {
                (_, 0) => return 0.0,
                (_, 1) | (0, _) => 0,
                (1, 2) => 0,
                (1, _) => 2,
                (2, 4..) => 3,
                _ => 1,
            };
            let part = format!("x:{}", parts[at]);
            declared_pixels(&part, "x", None).unwrap_or(0.0)
        };
        let border = |side: &str| {
            let whole = declaration(style, side).or_else(|| declaration(style, "border"));
            whole
                .filter(|it| !it.contains("none") && !it.contains("hidden"))
                .and_then(|it| {
                    let width = it.split_ascii_whitespace().find(|it| it.ends_with("px"))?;
                    declared_pixels(&format!("x:{width}"), "x", None)
                })
                .unwrap_or(0.0)
        };
        let around: f32 = (0..4).map(padding).sum::<f32>()
            + ["border-top", "border-right", "border-bottom", "border-left"]
                .into_iter()
                .map(border)
                .sum::<f32>();
        let visible = declaration(style, "background-color").is_some_and(|it| it != "transparent")
            || border("border-top") + border("border-bottom") + border("border-left") > 0.0;
        let sized = around > 0.0 && around <= AROUND_CAP;
        if !(sized && visible && is_short(doc, id)) {
            continue;
        }
        within.insert(id);
        changes.push((id, "display", "inline-block".to_owned()));
        // Le fond d'un élément en ligne épouse la police, pas l'interligne.
        changes.push((id, "line-height", "normal".to_owned()));
        for (name, own) in [
            ("margin-top", padding(0) + border("border-top")),
            ("margin-bottom", padding(1) + border("border-bottom")),
        ] {
            changes.push((id, name, format!("-{own}px")));
        }
    }
    apply(doc, changes);
}

/// Un texte court, sans saut de ligne ni bloc.
fn is_short(doc: &BaseDocument, id: NodeId) -> bool {
    let mut length = 0;
    let mut stack = vec![id];
    while let Some(at) = stack.pop() {
        let Some(node) = doc.get_node(at) else {
            continue;
        };
        if let Some(text) = node.text_data() {
            length += text
                .content
                .trim_ascii()
                .chars()
                .take(BUTTON_CAP + 1)
                .count();
        } else if node.element_data().is_some() && !INLINE.contains(&tag(doc, at)) {
            return false;
        }
        if length > BUTTON_CAP {
            return false;
        }
        stack.extend(node.children.iter());
    }
    length > 0
}

/// `dir="auto"` : le sens du premier caractère qui en a un. Le moteur l'ignore, et une réponse en
/// arabe ou en hébreu s'alignait du mauvais côté.
pub(crate) fn directions(doc: &mut BaseDocument) {
    let mut found = Vec::new();
    for id in elements(doc, |_| true) {
        let is_auto = doc
            .get_node(id)
            .and_then(|it| it.attr(local_name!("dir")))
            .is_some_and(|it| it.trim().eq_ignore_ascii_case("auto"));
        if !is_auto {
            continue;
        }
        let mut stack = vec![id];
        let mut direction = "ltr";
        // Un plafond : un message hostile met `auto` à chaque niveau d'un long emboîtement.
        for _ in 0..200 {
            let Some(node) = stack.pop().and_then(|it| doc.get_node(it)) else {
                break;
            };
            let letter = node
                .text_data()
                .and_then(|it| it.content.chars().take(2_000).find(|it| it.is_alphabetic()));
            if let Some(letter) = letter {
                if matches!(letter, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{feff}')
                {
                    direction = "rtl";
                }
                break;
            }
            stack.extend(node.children.iter().rev());
        }
        found.push((id, direction));
    }
    let mut mutator = doc.mutate();
    for (id, direction) in found {
        mutator.set_attribute(id, attribute(local_name!("dir")), direction);
    }
    drop(mutator);
    // Le moteur pose la puce à gauche quel que soit le sens, donc hors de la page : elle entre dans
    // le texte, où elle se range du bon côté.
    let (mut changes, mut bullets) = (Vec::new(), Vec::new());
    let mut stack = vec![(doc.root_node().id, false)];
    while let Some((id, inherited)) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        let said = declaration(style(doc, id), "direction").or_else(|| {
            node.attr(local_name!("dir"))
                .map(|it| it.trim().to_ascii_lowercase())
        });
        let leftwards = said.map_or(inherited, |it| it == "rtl");
        if leftwards && tag(doc, id) == "li" {
            // Une puce « dans le texte » se perd quand un bloc suit ce texte, une sous-liste par
            // exemple : elle est alors écrite.
            if holds_block(doc, id) && is_bulleted(doc, id) {
                bullets.extend(node.children.first().map(|&first| (id, first)));
            }
            changes.push((id, "list-style-position", "inside".to_owned()));
        }
        stack.extend(node.children.iter().map(|&it| (it, leftwards)));
    }
    apply(doc, changes);
    let mut mutator = doc.mutate();
    for (item, first) in bullets {
        let bullet = mutator.create_text_node("• ");
        mutator.insert_nodes_before(first, &[bullet]);
        mutator.set_style_property(item, "list-style-type", "none");
    }
}

/// Vrai si un élément de liste contient aussi un bloc.
fn holds_block(doc: &BaseDocument, item: NodeId) -> bool {
    doc.get_node(item).is_some_and(|it| {
        it.children.iter().any(|&it| {
            matches!(
                tag(doc, it),
                "ul" | "ol" | "div" | "p" | "table" | "blockquote"
            )
        })
    })
}

/// Vrai si l'élément appartient à une liste à puces que rien ne retire.
fn is_bulleted(doc: &BaseDocument, item: NodeId) -> bool {
    let list = doc.get_node(item).and_then(|it| it.parent);
    let said = |id| {
        let style = style(doc, id).to_ascii_lowercase();
        style.contains("list-style")
    };
    list.is_some_and(|list| tag(doc, list) == "ul" && !said(list)) && !said(item)
}

/// Les numéros d'une liste en lettres ou en chiffres romains : le moteur ignore `type`, et ne
/// connaît pas les romains, qu'il remplaçait par un carré. Un renvoi au « point b » ne désignait
/// plus rien.
///
/// Il compte aussi sans signe, et retire un au départ : `start="0"` débordait, et une liste qui part de
/// zéro ou d'en dessous était mal numérotée. Ces listes-là sont numérotées ici, elles aussi.
pub(crate) fn numbering(doc: &mut BaseDocument) {
    let mut changes = Vec::new();
    let mut unreadable = Vec::new();
    for id in elements(doc, |name| name == "ol") {
        let number = |id: NodeId, name| {
            doc.get_node(id)
                .and_then(|it| it.attr(name))
                .and_then(|it| it.trim().parse::<i32>().ok())
        };
        let start = number(id, local_name!("start"));
        let counted = start.is_none_or(|it| it > 0);
        let said = doc
            .get_node(id)
            .is_some_and(|it| it.attr(local_name!("start")).is_some());
        if said && (!counted || start.is_none()) {
            unreadable.push(id);
        }
        let own = style(doc, id);
        let declared = declaration(own, "list-style-type").or_else(|| {
            declaration(own, "list-style")?
                .split_ascii_whitespace()
                .find(|it| it.contains("roman"))
                .map(str::to_owned)
        });
        let kind = match (declared, doc.get_node(id)) {
            (Some(it), _) => it,
            (None, Some(node)) => match node.attr(local_name!("type")).map(str::trim) {
                Some("a") => "lower-alpha".to_owned(),
                Some("A") => "upper-alpha".to_owned(),
                Some("i") => "lower-roman".to_owned(),
                Some("I") => "upper-roman".to_owned(),
                _ if !counted => "decimal".to_owned(),
                _ => continue,
            },
            _ => continue,
        };
        let marked = !counted
            && matches!(
                kind.as_str(),
                "decimal" | "lower-alpha" | "upper-alpha" | "lower-latin" | "upper-latin"
            );
        if !kind.ends_with("-roman") && !marked {
            changes.push((id, "list-style-type", kind));
            continue;
        }
        let mut at = start.unwrap_or(1);
        let children = doc.get_node(id).map(|it| it.children.clone());
        for item in children.into_iter().flatten() {
            if tag(doc, item) != "li" {
                continue;
            }
            at = number(item, local_name!("value")).unwrap_or(at);
            let mark = match kind.as_str() {
                "decimal" => at.to_string(),
                it if it.ends_with("-roman") => roman(at),
                _ => letters(at),
            };
            let mark = if kind.starts_with("upper") {
                mark.to_ascii_uppercase()
            } else {
                mark
            };
            changes.push((item, "list-style-type", format!("\"{mark}. \"")));
            at = at.saturating_add(1);
        }
    }
    let mut mutator = doc.mutate();
    for id in unreadable {
        mutator.clear_attribute(id, attribute(local_name!("start")));
    }
    drop(mutator);
    apply(doc, changes);
}

/// Un nombre en lettres : a, b… z, aa ; en chiffres quand il n'y a pas de lettre pour lui.
fn letters(number: i32) -> String {
    let mut left = match u32::try_from(number) {
        Ok(it) if it > 0 => it,
        _ => return number.to_string(),
    };
    let mut out = Vec::new();
    while left > 0 {
        left -= 1;
        out.extend(char::from_digit(left % 26 + 10, 36));
        left /= 26;
    }
    out.iter().rev().collect()
}

/// Un nombre en chiffres romains ; en chiffres arabes hors de ce qu'ils savent écrire.
fn roman(number: i32) -> String {
    const MARKS: [(i32, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    if !(1..4000).contains(&number) {
        return number.to_string();
    }
    let (mut left, mut out) = (number, String::new());
    for (value, mark) in MARKS {
        while left >= value {
            out.push_str(mark);
            left -= value;
        }
    }
    out
}

/// Les polices que Windows n'a pas et qu'il remplace, comme tout navigateur y fait. Le moteur
/// tombait sur la police à empattements par défaut : `Helvetica` seule est ce qu'écrit Apple Mail.
const ALIASES: [(&str, &str); 4] = [
    ("helvetica neue", "arial"),
    ("helvetica", "arial"),
    ("times", "times new roman"),
    ("courier", "courier new"),
];

pub(crate) fn font_aliases(doc: &mut BaseDocument, known: impl Fn(&str) -> bool) {
    let missing: Vec<(&str, &str)> = ALIASES
        .into_iter()
        .filter(|(name, instead)| !known(name) && known(instead))
        .collect();
    let renamed = |value: &str| {
        let mut changed = false;
        let names: Vec<String> = value
            .split(',')
            .map(|part| {
                // Dans le raccourci `font`, la taille précède le premier nom.
                let bare = part.trim().trim_end_matches(['"', '\'']);
                for (name, instead) in &missing {
                    let Some(before) = bare.strip_suffix(name) else {
                        continue;
                    };
                    let quoted = before.ends_with(['"', '\'']);
                    let before = before.trim_end_matches(['"', '\'']);
                    if quoted || before.is_empty() || before.ends_with(' ') {
                        changed = true;
                        return format!("{before}\"{instead}\"");
                    }
                }
                part.trim().to_owned()
            })
            .collect();
        changed.then(|| names.join(","))
    };
    let mut changes = Vec::new();
    for id in elements(doc, |_| true) {
        let style = style(doc, id);
        for name in ["font", "font-family"] {
            if let Some(value) = declaration(style, name).and_then(|it| renamed(&it)) {
                changes.push((id, name, value));
            }
        }
        if tag(doc, id) == "font"
            && !says(style, "font")
            && !says(style, "font-family")
            && let Some(value) = doc
                .get_node(id)
                .and_then(|it| it.attr(local_name!("face")))
                .and_then(|it| renamed(&it.to_lowercase()))
        {
            changes.push((id, "font-family", value));
        }
    }
    apply(doc, changes);
}

/// Les tabulations d'un texte qui garde ses blancs deviennent des espaces, de huit en huit : le
/// moteur les dessinait comme un caractère absent, un carré vide.
pub(crate) fn tabs(doc: &mut BaseDocument) {
    let mut changes = Vec::new();
    let mut room = TABS_CAP;
    // Chaque nœud avec ce que son parent fait des blancs.
    let mut stack = vec![(doc.root_node().id, false)];
    while let Some((id, parent)) = stack.pop() {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        if let Some(text) = node.text_data() {
            if parent && text.content.contains('\t') {
                let (mut out, mut column) = (String::new(), 0_usize);
                for letter in text.content.chars() {
                    match letter {
                        '\t' => {
                            let wide = (8 - column % 8).min(room + 1);
                            room -= wide - 1;
                            out.extend(std::iter::repeat_n(' ', wide));
                            column += wide;
                        }
                        '\n' => {
                            out.push(letter);
                            column = 0;
                        }
                        _ => {
                            out.push(letter);
                            column += 1;
                        }
                    }
                }
                changes.push((id, out));
            }
            continue;
        }
        let own = declaration(style(doc, id), "white-space").map(|it| it.starts_with("pre"));
        let kept = own.unwrap_or(parent || tag(doc, id) == "pre");
        stack.extend(node.children.iter().map(|&it| (it, kept)));
    }
    let mut mutator = doc.mutate();
    for (id, text) in changes {
        mutator.set_node_text(id, &text);
    }
}

/// Les tableaux aux bordures fusionnées. Le moteur en trace la grille entière, donc un trait barrait
/// le texte d'une cellule qui couvre plusieurs lignes, et il compte la bordure de chaque cellule en
/// plus de la grille : deux pixels de trop par ligne. Les bordures sont donc séparées, et chaque
/// cellule n'en garde que ce que sa voisine ne dessine pas.
pub(crate) fn merged_grids(doc: &mut BaseDocument) {
    let mut changes = Vec::new();
    for table in elements(doc, |name| name == "table") {
        let own = style(doc, table);
        if declaration(own, "border-collapse").is_none_or(|it| it != "collapse") {
            continue;
        }
        let cells = cells_of(doc, table);
        let ruled = doc
            .get_node(table)
            .and_then(|it| it.attr(local_name!("border")))
            .is_some_and(|it| it.trim() != "0")
            || cells.iter().any(|&id| says(style(doc, id), "border"));
        if !ruled || !same_borders(doc, table) {
            continue;
        }
        let mut rows = Vec::new();
        let mut last = None;
        for &id in &cells {
            let row = doc.get_node(id).and_then(|it| it.parent);
            if row != last || rows.is_empty() {
                last = row;
                rows.push(Vec::new());
            }
            if let Some(row) = rows.last_mut() {
                row.push(id);
            }
        }
        let numbered = rows.iter().enumerate().flat_map(|(at, row)| {
            let at = u16::try_from(at).unwrap_or(u16::MAX);
            row.iter().map(move |&id| (id, at))
        });
        let Some(places) = places(doc, numbered, crate::columns::SPAN_CAP) else {
            continue;
        };
        changes.push((table, "border-collapse", "separate".to_owned()));
        changes.push((table, "border-spacing", "0".to_owned()));
        changes.push((table, "border-width", "0".to_owned()));
        let first = rows.first().map_or(0, Vec::len);
        for (at, place) in places.iter().enumerate() {
            if at >= first {
                changes.push((place.id, "border-top-width", "0".to_owned()));
            }
            if place.column > 0 {
                changes.push((place.id, "border-left-width", "0".to_owned()));
            }
        }
    }
    apply(doc, changes);
}

#[cfg(test)]
mod tests {
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;

    use super::{TABS_CAP, letters, roman, tabs};

    #[test]
    fn numbers_are_written_in_letters() {
        for (number, expected) in [
            (1, "a"),
            (26, "z"),
            (27, "aa"),
            (52, "az"),
            (0, "0"),
            (-3, "-3"),
        ] {
            assert_eq!(letters(number), expected);
        }
    }

    #[test]
    fn numbers_are_written_in_roman() {
        for (number, expected) in [
            (1, "i"),
            (4, "iv"),
            (9, "ix"),
            (1994, "mcmxciv"),
            (0, "0"),
            (-3, "-3"),
            (4000, "4000"),
        ] {
            assert_eq!(roman(number), expected);
        }
    }

    /// Ce que pèse le texte d'une page une fois ses tabulations remplacées.
    fn weight(html: &str) -> usize {
        let mut doc = HtmlDocument::from_html(html, DocumentConfig::default());
        tabs(&mut doc);
        assert!(!doc.tree().iter().any(|(_, it)| {
            it.text_data()
                .is_some_and(|text| text.content.contains('\t'))
        }));
        doc.tree()
            .iter()
            .filter_map(|(_, it)| Some(it.text_data()?.content.len()))
            .sum()
    }

    /// Les tabulations n'ajoutent pas plus que leur plafond, même réparties dans plusieurs textes.
    #[test]
    fn tabs_do_not_multiply_the_page() {
        // Sous le plafond, chacune va à la colonne suivante.
        assert_eq!(weight(&format!("<pre>{}</pre>", "\t".repeat(1_000))), 8_000);
        let many = "\t".repeat(100_000);
        let html = format!("<pre>{many}</pre><pre>{many}</pre><pre>{many}</pre>");
        assert_eq!(weight(&html), 300_000 + TABS_CAP);
    }
}
