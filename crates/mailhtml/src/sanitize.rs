//! Assainissement du HTML d'un message, en liste blanche, via `ammonia`.
//!
//! La **deuxième** barrière de `docs/PRIVACY.md`. La première est la CSP, appliquée par le
//! moteur de rendu ([`crate::csp`]) ; celle-ci est appliquée par nous. Les deux sont
//! redondantes à dessein : une CSP mal formée ne doit pas être un point de défaillance
//! unique, et un bug ici ne doit pas être un point de défaillance unique non plus.
//!
//! **Liste blanche, jamais liste noire.** Une balise inconnue est refusée par défaut, pas
//! autorisée par oubli. C'est ce qui fait qu'une balise inventée demain — ou une qu'on a
//! simplement oubliée — ne passe pas.
//!
//! ## Le déblocage des images a imposé une correction
//!
//! `docs/PRIVACY.md` demande deux choses qui semblent se contredire : « aucune URL distante
//! dans la sortie » (§5, et le test du critère 8) et « un bandeau *Afficher les images*,
//! valable pour ce message uniquement » (§2). Un assainisseur qui supprime définitivement
//! les `src` distants rend le deuxième impossible.
//!
//! La sortie retenue : [`clean`] prend une [`Policy`]. Par défaut elle bloque, et le
//! déblocage est un **nouvel appel** avec `allow_remote_images`, pas une modification du
//! document déjà rendu. Conséquences directes, toutes souhaitables :
//!
//! - la sortie bloquée ne contient aucune URL distante *en position chargeable*, donc le
//!   test du critère 8 dit exactement ce qu'il prétend dire ;
//! - le déblocage ne persiste rien, puisqu'il n'y a rien à persister — c'est un rendu, pas
//!   un état ;
//! - le nombre d'images bloquées est un sous-produit du rendu, donc il ne peut pas
//!   diverger de ce qui a réellement été retiré.
//!
//! Le pendant côté CSP — une politique qui autorise `img-src https:` quand l'utilisateur a
//! débloqué — appartient à l'UI et arrive avec elle.
//!
//! ## Les `<style>` sont supprimés, et c'est un compromis assumé
//!
//! `ammonia` n'assainit **pas** le contenu d'une feuille de style : autoriser la balise
//! laisserait passer `@import url(https://…)` intact. Écrire nous-mêmes un demi-analyseur
//! CSS produirait exactement la barrière approximative contre laquelle `docs/PRIVACY.md`
//! met en garde. Les blocs `<style>` partent donc entièrement, contenu compris.
//!
//! Ce qui reste : l'attribut `style`, que `ammonia` sait analyser pour de vrai, filtré par
//! **liste blanche de propriétés**. Aucune propriété porteuse d'`url()` n'y figure —
//! `background`, `background-image`, `list-style-image`, `content`, `cursor`, `filter` sont
//! absentes. Et une valeur qui porterait quand même `url(` est retirée avec sa déclaration.
//! Couleurs, polices, espacements, bordures et alignements de tableau survivent, ce qui
//! couvre l'essentiel de la mise en forme d'un mail. Une seule valeur est lue avant ce filtre :
//! un `background` qui n'est qu'une couleur devient un `background-color` (`background.rs`).
//!
//! Le coût est réel sur les mails très mis en page. Un véritable assainisseur CSS est
//! l'amélioration de phase 2 ; d'ici là, la version conservatrice est la bonne pour une
//! deuxième ceinture.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use ammonia::{Builder, UrlRelative};

use crate::visible::{Declarations, Read, read_length};

/// Ce que l'appelant autorise pour ce rendu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Policy {
    /// Laisser les `src` distants sur les images.
    ///
    /// Faux par défaut, et le défaut est le seul mode utilisé tant que l'utilisateur n'a
    /// pas cliqué. Vrai correspond à « Afficher les images » sur **ce** message : le mode
    /// ne se mémorise pas, il se redemande.
    pub allow_remote_images: bool,
    /// Garder `src="cid:…"` sur les images.
    ///
    /// Un `cid:` désigne une autre partie **du même message** : il ne provoque aucune requête, et
    /// aucun moteur ne sait le résoudre seul. Faux par défaut : la source est retirée. Seul un
    /// client qui va chercher la pièce lui-même le demande.
    pub keep_cid: bool,
}

/// Le résultat d'un assainissement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleaned {
    /// Le HTML à rendre.
    pub html: String,
    /// Nombre de sources d'images distantes retirées.
    ///
    /// Zéro quand la politique les autorise : ce compteur dit ce qui a été **retiré**, pas
    /// ce qui existe. Pour savoir ce que le message contient, voir [`crate::trackers`].
    pub blocked_images: usize,
}

/// Assainit le corps HTML d'un message.
///
/// Ne rend jamais d'erreur : un HTML illisible, tronqué ou hostile produit une sortie plus
/// pauvre, jamais un échec. Un message qu'on n'arrive pas à assainir se lit en texte, il ne
/// fait pas tomber le lecteur. Un document au-delà des bornes de [`crate::bounds`] est donc rendu
/// en texte, avec une phrase qui le dit, et repasse ici comme les autres.
#[must_use]
pub fn clean(html: &str, policy: Policy) -> Cleaned {
    let html = if crate::bounds::within(html) {
        Cow::Borrowed(html)
    } else {
        Cow::Owned(crate::bounds::as_text(html))
    };

    // `ammonia` ne rend pas le nombre d'attributs retirés : on le compte dans le filtre.
    let blocked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&blocked);
    let mut builder = Builder::default();
    configure(&mut builder);
    if policy.keep_cid {
        // Le schéma passe alors la liste blanche partout ; `filter_attribute` le refuse hors de
        // `src` sur une image.
        builder.add_url_schemes(["cid"]);
    }
    builder.attribute_filter(move |element, attribute, value| {
        filter_attribute(element, attribute, value, policy, &counter)
    });

    Cleaned {
        html: builder.clean(&html).to_string(),
        blocked_images: blocked.load(std::sync::atomic::Ordering::Relaxed),
    }
}

/// Applique la liste blanche au constructeur.
fn configure(builder: &mut Builder<'static>) {
    builder
        .tags(tags().clone())
        // Le contenu part avec la balise, pas seulement la balise. Sans ça, le corps d'un
        // `<script>` se retrouverait affiché en texte au milieu du message — inoffensif mais
        // absurde — et celui d'un `<style>` ferait fuiter des URL dans le texte indexé.
        .clean_content_tags(stripped_with_content().clone())
        .generic_attributes(generic_attributes().clone())
        .tag_attributes(tag_attributes().clone())
        .url_schemes(url_schemes().clone())
        .filter_style_properties(style_properties().clone())
        // Un mail n'a pas d'URL de base. Une URL relative se résoudrait contre l'origine de
        // l'`<iframe>` — et comme la CSP autorise `img-src 'self'`, un `<img src="/pixel">`
        // atteindrait *notre* démon. Refuser le relatif ferme ce chemin.
        .url_relative(UrlRelative::Deny)
        // Le `sandbox` empêche déjà l'accès à l'ouvreur ; le `rel` le rappelle au cas où le
        // lien serait ouvert hors de l'`<iframe>`.
        .link_rel(Some("noopener noreferrer nofollow"))
        .strip_comments(true);
}

/// Décide du sort d'un attribut autorisé.
///
/// Appelé après la liste blanche, sur ce qui a déjà survécu. Trois choses s'y jouent que la
/// liste blanche ne sait pas exprimer : les `data:` ne sont acceptables que sur une image,
/// les `src` distants dépendent de la politique, et un `javascript:` ne doit pas dépendre
/// d'un seul mécanisme pour être écarté.
fn filter_attribute<'v>(
    element: &str,
    attribute: &str,
    value: &'v str,
    policy: Policy,
    blocked: &std::sync::atomic::AtomicUsize,
) -> Option<Cow<'v, str>> {
    let scheme = scheme_of(value);

    // Ceinture : `ammonia` a déjà écarté ces schémas par `url_schemes`. On ne s'en remet pas
    // à un seul mécanisme pour la chose la plus dangereuse du lot.
    if matches!(
        scheme.as_deref(),
        Some("javascript" | "vbscript" | "livescript" | "file" | "about")
    ) {
        return None;
    }

    if attribute == "src" && element == "img" {
        return match scheme.as_deref() {
            // Une image embarquée : elle ne provoque aucune requête, et c'est le seul usage
            // de `data:` que `docs/PRIVACY.md` accepte.
            Some("data") if is_image_data_url(value) => Some(Cow::Borrowed(value)),
            Some("data") => None,
            // `cid:` désigne une pièce jointe du message lui-même. Recomposé, jamais recopié.
            Some("cid") if policy.keep_cid => {
                content_id(value).map(|id| Cow::Owned(format!("cid:{id}")))
            }
            Some("cid") => None,
            Some(_) if policy.allow_remote_images => Some(Cow::Borrowed(value)),
            Some(_) => {
                blocked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                None
            }
            None => None,
        };
    }

    // Hors image, un `cid:` ne désigne rien qu'on sache montrer. Seulement sur un attribut qui
    // porte une URL : un `title` qui commence par « cid: » est du texte.
    if scheme.as_deref() == Some("cid") && attribute == "href" {
        return None;
    }

    // Hors image, `data:` est refusé : c'est un document arbitraire déguisé en lien.
    if scheme.as_deref() == Some("data") {
        return None;
    }

    // Une réécriture, pas une permission : `ammonia` applique la liste blanche des propriétés
    // après ce filtre, sur ce que nous rendons. Le retrait des `url()` passe **en dernier** : il
    // juge ce qui sort, y compris ce que la réécriture aurait recopié.
    if attribute == "style" {
        let kept = match crate::background::as_colour(value) {
            Cow::Borrowed(style) => without_css_requests(style),
            Cow::Owned(style) => Cow::Owned(without_css_requests(&style).into_owned()),
        };
        return Some(if element == "img" {
            kept
        } else {
            match without_fixed_heights(element, &kept) {
                Some(style) => Cow::Owned(style),
                None => kept,
            }
        });
    }

    Some(Cow::Borrowed(value))
}

/// Retire d'un attribut `style` les déclarations qui portent de quoi demander une ressource, un
/// échappement CSS, qui l'écrirait autrement, ou une marge négative, qui pose un bloc sur un autre.
///
/// La liste blanche des propriétés ne suffit pas : elle juge le nom, et `border: url(…)` a un nom
/// permis. Un moteur conforme jetterait la déclaration ; la garantie ne doit pas dépendre de lui.
///
/// Ce qui est gardé ne contient **aucune** de ces suites de caractères, où qu'on place les
/// frontières : c'est ce qui rend la propriété vraie même si ce découpage et celui du moteur
/// divergent. Le découpage ne décide que de ce qu'on perd à côté.
fn without_css_requests(style: &str) -> Cow<'_, str> {
    let harmless = |css: &str| {
        let css = css.to_ascii_lowercase();
        !css.contains('\\')
            && !CSS_REQUESTS.iter().any(|it| css.contains(it))
            && !has_negative_margin(&css)
    };
    if harmless(style) {
        return Cow::Borrowed(style);
    }
    let kept: Vec<&str> = declarations(style)
        .into_iter()
        .filter(|it| harmless(it))
        .collect();
    Cow::Owned(kept.join(";"))
}

/// Vrai si ce CSS, en minuscules, parle de marge et porte un nombre négatif ou un calcul.
///
/// `text-indent` reste : les puces de Word sont un retrait négatif, qui ne déplace qu'une ligne.
fn has_negative_margin(css: &str) -> bool {
    let negative = |pair: &[u8]| pair[0] == b'-' && (pair[1].is_ascii_digit() || pair[1] == b'.');
    css.contains("margin") && (css.contains('(') || css.as_bytes().windows(2).any(negative))
}

/// Une hauteur imposée devient une hauteur **au moins**, hors des images. `None` : rien à changer.
///
/// Une boîte moins haute que son contenu le laisse déborder, et `overflow` n'est pas permis : ce qui
/// déborde se dessine sur le bloc suivant, et le message fait lire autre chose que ce qui y est écrit.
/// `height` devient donc `min-height`, et `max-height` s'en va. Une rangée ou une cellule de tableau
/// garde sa hauteur, qui est déjà un minimum, tant qu'elle le reste ; nulle, elle s'en va.
///
/// Une boîte sans hauteur **et** à `overflow:hidden` est l'accroche que les boîtes de réception
/// affichent : elle ne se voit dans aucun lecteur, donc ici non plus. Sans hauteur veut dire **zéro**, et
/// ni bordure ni marge intérieure : un filet de deux pixels, une boîte à proportions se voient.
///
/// Ce qui est gardé ne contient plus ces noms ailleurs qu'à leur place : la propriété tient même si
/// ce découpage et celui du moteur divergent.
fn without_fixed_heights(element: &str, style: &str) -> Option<String> {
    let lower = style.to_ascii_lowercase();
    if !lower.replace("line-height", "").contains("height") {
        return None;
    }
    let table = matches!(element, "tr" | "thead" | "tbody" | "tfoot" | "td" | "th")
        && !lower.contains("display");
    // Un commentaire cacherait un nom au découpage. On les ôte, et un reste fait tout refuser.
    let mut plain = String::with_capacity(style.len());
    let mut rest = style;
    while let Some((before, after)) = rest.split_once("/*") {
        plain.push_str(before);
        plain.push(' ');
        rest = after.split_once("*/").map_or("", |(_, after)| after);
    }
    plain.push_str(rest);
    if plain.contains("/*") || plain.contains("*/") {
        return Some(String::new());
    }
    let lower = plain.to_ascii_lowercase();
    let all = Declarations::of(&lower);
    // La dernière valeur gagne, et seul un zéro qu'on comprend est zéro. `None` : la hauteur du contenu.
    let last = |name: &str| {
        let it = all.last(name)?;
        let content = matches!(it, "auto" | "none" | "inherit" | "initial" | "unset")
            || it.contains("-content")
            || it.contains("height");
        match read_length(it, 16.0) {
            _ if content => None,
            Read::Parent => None,
            Read::Value(pixels) if pixels < 0.0 => None,
            // Un pourcentage de rien n'est pas zéro : il suit le contenu.
            Read::Value(pixels) if !it.ends_with('%') => Some((it.to_owned(), Some(pixels))),
            Read::Value(_) | Read::Unknown => Some((it.to_owned(), None)),
        }
    };
    let pixels = |it: &Option<(String, Option<f32>)>| it.as_ref().and_then(|it| it.1);
    let (height, least, most) = (last("height"), last("min-height"), last("max-height"));
    let zero = |it: &Option<(String, Option<f32>)>| pixels(it) == Some(0.0);
    let clipped = !table && is_clipped(&all);
    if clipped
        && (zero(&height) || zero(&most))
        && (least.is_none() || zero(&least))
        && !has_edges(&all)
    {
        return Some("display:none".to_owned());
    }
    let mut kept: Vec<String> = declarations(&plain)
        .into_iter()
        .filter_map(|it| {
            let (name, value) = it.split_once(':')?;
            let name = name.trim().to_ascii_lowercase();
            let speaks = name != "line-height" && name.contains("height");
            (!speaks && !value.to_ascii_lowercase().contains("height")).then(|| it.to_owned())
        })
        .collect();
    let mut least = least;
    if table {
        // Le moteur prend une cellule à zéro au mot, et pose la rangée d'après dessus.
        if let Some((height, _)) = height.filter(|it| it.1 != Some(0.0)) {
            kept.push(format!("height:{height}"));
        }
    } else if let Some(height) = height {
        // Un filet et l'espace insécable qu'il porte souvent : sans ceci, il aurait la hauteur du texte.
        let thin = height.1.is_some_and(|it| it > 0.0 && it < 4.0);
        if clipped && thin && !["font", "line-height"].iter().any(|it| all.names(it)) {
            kept.push(format!("line-height:{}", height.0));
        }
        // La plus grande des deux : un minimum déjà écrit ne se perd pas.
        let taller = match (&least, height.1) {
            (None, _) => true,
            (Some((_, Some(least))), Some(height)) => height > *least,
            (Some((_, Some(least))), None) => *least == 0.0,
            _ => false,
        };
        if taller {
            least = Some(height);
        }
    }
    if let Some((least, _)) = least {
        kept.push(format!("min-height:{least}"));
    }
    Some(kept.join(";"))
}

/// Vrai si ce qui dépasse en hauteur ne se voit pas.
fn is_clipped(all: &Declarations<'_>) -> bool {
    let mut clipped = false;
    for (name, value) in all.in_order() {
        if matches!(name, "overflow" | "overflow-y") {
            let words: Vec<&str> = value.split_whitespace().collect();
            clipped = matches!(words[..], ["hidden" | "clip"] | [_, "hidden" | "clip"])
                && words
                    .iter()
                    .all(|it| matches!(*it, "hidden" | "clip" | "visible" | "auto" | "scroll"));
        }
    }
    clipped
}

/// Vrai si la boîte se voit même sans contenu : une bordure, ou une marge intérieure en haut ou en bas.
fn has_edges(all: &Declarations<'_>) -> bool {
    let drawn = |it: &str| !matches!(read_length(it, 16.0), Read::Value(0.0));
    let (mut above, mut below) = (false, false);
    for (name, value) in all.in_order() {
        match name {
            "padding" => {
                let sides: Vec<&str> = value.split_whitespace().collect();
                above = sides.first().is_some_and(|it| drawn(it));
                below = sides.get(2).map_or(above, |it| drawn(it));
            }
            "padding-top" => above = drawn(value),
            "padding-bottom" => below = drawn(value),
            _ if name.starts_with("border") => {
                const LINES: &[&str] = &[
                    "solid", "dashed", "dotted", "double", "groove", "ridge", "inset", "outset",
                ];
                if value.split_whitespace().any(|it| LINES.contains(&it)) {
                    return true;
                }
            }
            _ => {}
        }
    }
    above || below
}

/// Les fonctions CSS qui désignent une ressource. Les formes préfixées contiennent ces noms.
const CSS_REQUESTS: &[&str] = &[
    "url(",
    "src(",
    "image(",
    "image-set(",
    "cross-fade(",
    "element(",
    "paint(",
];

/// Découpe un attribut `style` à ses `;`, hors des guillemets et des parenthèses : une image en
/// `data:` porte un `;`, et couper là emporterait la déclaration suivante avec elle.
pub(crate) fn declarations(style: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let (mut start, mut depth, mut quote) = (0, 0usize, None);
    for (at, byte) in style.bytes().enumerate() {
        match (quote, byte) {
            (Some(open), _) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, b'"' | b'\'') => quote = Some(byte),
            (None, b'(') => depth += 1,
            (None, b')') => depth = depth.saturating_sub(1),
            (None, b';') if depth == 0 => {
                found.push(&style[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    found.push(&style[start..]);
    found
}

/// Le schéma d'une URL, en minuscules, sans son `:`.
///
/// Écrit à la main plutôt qu'avec un analyseur d'URL : il faut reconnaître ce qu'un **moteur
/// de rendu** considérerait comme un schéma, y compris les formes tordues qu'une
/// bibliothèque stricte refuserait d'analyser et rendrait donc « sans schéma ». Les espaces
/// et caractères de contrôle intercalés sont retirés, parce que `java\tscript:` est du
/// JavaScript pour un navigateur.
pub(crate) fn scheme_of(value: &str) -> Option<String> {
    let mut scheme = String::new();
    for character in value.chars() {
        match character {
            ':' => {
                return if scheme.is_empty() {
                    None
                } else {
                    Some(scheme.to_lowercase())
                };
            }
            // Tabulations, sauts de ligne et caractères de contrôle sont ignorés par les
            // navigateurs au milieu d'un schéma. Les ignorer aussi.
            c if c.is_whitespace() || c.is_control() => {}
            c if c.is_alphanumeric() || matches!(c, '+' | '-' | '.') => scheme.push(c),
            // Tout autre caractère termine ce qui aurait pu être un schéma : ce qui précède
            // n'en était pas un.
            _ => return None,
        }
    }
    None
}

/// La longueur maximale d'une référence `cid:`, échappements `%XX` compris.
const MAX_CID: usize = 1024;

/// L'identifiant d'une URL `cid:`, s'il a la forme d'un identifiant et de rien d'autre.
///
/// Plus étroit que la RFC 2392, à dessein : une valeur qui ressemblerait à une adresse — `//hôte`,
/// un second schéma — n'est pas gardée, même si rien ne la résoudrait. Et le schéma doit être écrit
/// tel quel : `scheme_of` reconnaît `c\tid:` pour le **refuser**, pas pour l'accepter.
fn content_id(value: &str) -> Option<&str> {
    let (scheme, id) = value.trim().split_once(':')?;
    let plain = scheme.eq_ignore_ascii_case("cid")
        && !id.is_empty()
        && id.len() <= MAX_CID
        && !id.starts_with('/')
        && !id.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, ':' | '\\' | '"' | '\'' | '`' | '<' | '>' | '(' | ')')
        });
    plain.then_some(id)
}

/// Vrai si une URL `data:` porte une image.
fn is_image_data_url(value: &str) -> bool {
    let rest = value
        .split_once(':')
        .map_or("", |(_, rest)| rest)
        .trim_start();
    let media_type = rest.split([';', ',']).next().unwrap_or_default().trim_end();
    // Une liste blanche : `image/svg+xml` n'y est pas, un SVG est un document, il peut porter des
    // scripts et des références externes. L'exclure par son nom ne suffisait pas : un navigateur
    // retire les tabulations d'une URL, et `s\tvg` en est un pour lui.
    const IMAGES: &[&str] = &[
        "png",
        "x-png",
        "apng",
        "jpeg",
        "jpg",
        "pjpeg",
        "gif",
        "webp",
        "avif",
        "bmp",
        "x-ms-bmp",
        "tiff",
        "x-icon",
        "vnd.microsoft.icon",
        // Le nom que `mailview` donne, avant d'assainir, aux images jointes au message.
        "x-mailview-part",
    ];
    media_type
        .to_ascii_lowercase()
        .strip_prefix("image/")
        .is_some_and(|kind| IMAGES.contains(&kind))
}

/// Les balises autorisées.
fn tags() -> &'static HashSet<&'static str> {
    static TAGS: OnceLock<HashSet<&'static str>> = OnceLock::new();
    TAGS.get_or_init(|| {
        [
            // Structure et texte.
            "a",
            "abbr",
            "address",
            "b",
            "big",
            "blockquote",
            "br",
            "caption",
            "center",
            "cite",
            "code",
            "col",
            "colgroup",
            "dd",
            "del",
            "dfn",
            "div",
            "dl",
            "dt",
            "em",
            "figcaption",
            "figure",
            "font",
            "h1",
            "h2",
            "h3",
            "h4",
            "h5",
            "h6",
            "hr",
            "i",
            "img",
            "ins",
            "kbd",
            "li",
            "mark",
            "ol",
            "p",
            "pre",
            "q",
            "s",
            "samp",
            "small",
            "span",
            "strike",
            "strong",
            "sub",
            "sup",
            "table",
            "tbody",
            "td",
            "tfoot",
            "th",
            "thead",
            "time",
            "tr",
            "tt",
            "u",
            "ul",
            "var",
            "wbr",
        ]
        .into_iter()
        .collect()
    })
}

/// Les balises dont le contenu part avec elles.
///
/// `svg` et `math` y figurent : ce sont des espaces de noms étrangers, historiquement la
/// source des contournements par re-analyse (*mXSS*), et un `<svg>` peut porter des
/// références externes. Les laisser en liste noire de contenu plutôt qu'en simple omission
/// évite que leur intérieur remonte en texte.
fn stripped_with_content() -> &'static HashSet<&'static str> {
    static STRIPPED: OnceLock<HashSet<&'static str>> = OnceLock::new();
    STRIPPED.get_or_init(|| {
        [
            "script",
            "style",
            "title",
            "head",
            "noscript",
            "template",
            "svg",
            "math",
            "object",
            "embed",
            "iframe",
            "frame",
            "frameset",
            "applet",
            "form",
            "input",
            "button",
            "select",
            "option",
            "textarea",
            "base",
            "link",
            "meta",
            "canvas",
            "audio",
            "video",
            "source",
            "track",
            "portal",
            "xmp",
            "plaintext",
            "listing",
        ]
        .into_iter()
        .collect()
    })
}

/// Les attributs acceptés sur n'importe quelle balise autorisée.
fn generic_attributes() -> &'static HashSet<&'static str> {
    static GENERIC: OnceLock<HashSet<&'static str>> = OnceLock::new();
    GENERIC.get_or_init(|| {
        ["title", "dir", "lang", "align", "style"]
            .into_iter()
            .collect()
    })
}

/// Les attributs acceptés balise par balise.
///
/// Ni `id`, ni `class`, ni `name` : ils ne servent à rien sans CSS externe ni script, et un
/// `id` recopié dans le document de l'UI serait une collision avec les nôtres.
fn tag_attributes() -> &'static HashMap<&'static str, HashSet<&'static str>> {
    static ATTRIBUTES: OnceLock<HashMap<&'static str, HashSet<&'static str>>> = OnceLock::new();
    ATTRIBUTES.get_or_init(|| {
        let cell: HashSet<&str> = [
            "colspan", "rowspan", "align", "valign", "width", "height", "bgcolor", "nowrap",
        ]
        .into_iter()
        .collect();
        let table: HashSet<&str> = [
            "align",
            "width",
            "border",
            "cellpadding",
            "cellspacing",
            "bgcolor",
        ]
        .into_iter()
        .collect();

        HashMap::from([
            ("a", ["href"].into_iter().collect()),
            (
                "img",
                ["src", "alt", "width", "height"].into_iter().collect(),
            ),
            ("td", cell.clone()),
            ("th", cell),
            ("table", table),
            ("tr", ["align", "valign", "bgcolor"].into_iter().collect()),
            ("col", ["span", "width", "align"].into_iter().collect()),
            ("colgroup", ["span", "width", "align"].into_iter().collect()),
            ("font", ["color", "face", "size"].into_iter().collect()),
            ("ol", ["start", "type"].into_iter().collect()),
            ("time", ["datetime"].into_iter().collect()),
        ])
    })
}

/// Les schémas d'URL acceptés.
///
/// `http` et `https` restent : un lien n'est pas chargé, il est **navigué au clic**, et
/// `docs/PRIVACY.md` §6 demande que sa cible réelle soit visible avant. Ce qui déciderait de
/// charger quelque chose — un `src` d'image — est traité à part dans [`filter_attribute`].
fn url_schemes() -> &'static HashSet<&'static str> {
    static SCHEMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    SCHEMES.get_or_init(|| {
        ["http", "https", "mailto", "tel", "data"]
            .into_iter()
            .collect()
    })
}

/// Les propriétés CSS acceptées dans un attribut `style`.
///
/// **Aucune ne peut porter une `url()`.** `background`, `background-image`,
/// `list-style-image`, `border-image`, `content`, `cursor`, `filter`, `src` et `mask` sont
/// absentes. Le nom ne suffit pas pour autant : `border: url(…)` porte un nom permis, et c'est
/// [`without_css_requests`] qui juge les valeurs.
///
/// `position`, `top`, `left`, `right`, `bottom`, `z-index` et `transform` sont absentes
/// aussi : elles permettent de superposer du contenu pour faire lire autre chose que ce qui
/// est affiché. `height` et `max-height` y serviraient de même : [`without_fixed_heights`].
fn style_properties() -> &'static HashSet<&'static str> {
    static PROPERTIES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    PROPERTIES.get_or_init(|| {
        [
            "color",
            "background-color",
            "font",
            "font-family",
            "font-size",
            "font-style",
            "font-weight",
            "font-variant",
            "line-height",
            "letter-spacing",
            "word-spacing",
            "text-align",
            "text-decoration",
            "text-indent",
            "text-transform",
            "vertical-align",
            "white-space",
            "word-break",
            "overflow-wrap",
            "direction",
            "margin",
            "margin-top",
            "margin-right",
            "margin-bottom",
            "margin-left",
            "padding",
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
            "border",
            "border-top",
            "border-right",
            "border-bottom",
            "border-left",
            "border-color",
            "border-style",
            "border-width",
            "border-radius",
            "border-collapse",
            "border-spacing",
            "width",
            "height",
            "min-width",
            "max-width",
            "min-height",
            "max-height",
            "display",
            "float",
            "clear",
            "list-style-type",
            "table-layout",
            "caption-side",
            "empty-cells",
            "opacity",
        ]
        .into_iter()
        .collect()
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Assainit avec la politique par défaut — celle qui s'applique tant que l'utilisateur
    /// n'a rien cliqué, donc celle qui compte.
    fn blocked(html: &str) -> String {
        clean(html, Policy::default()).html
    }

    /// Les deux passes sur `style` tiennent ensemble : sans la première, la couleur de fond est
    /// perdue avec `background` ; sans la seconde, l'`url()` sort sous un nom permis.
    #[test]
    fn a_background_colour_survives_and_the_url_beside_it_does_not() {
        let html = r#"<p style="background:#334c85;color:url(http://x.invalid/a)">x</p>"#;
        let once = blocked(html);
        assert!(once.contains("background-color:#334c85"), "{once}");
        assert!(
            !once.contains("url") && !once.contains("x.invalid"),
            "{once}"
        );
        assert_eq!(
            blocked(&once),
            once,
            "assainir deux fois change quelque chose"
        );
    }

    /// Une boîte plus petite que son contenu le poserait sur le bloc suivant.
    #[test]
    fn a_fixed_height_becomes_a_minimum() {
        let style = |tag: &str, style: &str| {
            let html =
                format!("<table><tr><td><{tag} style=\"{style}\">x</{tag}></td></tr></table>");
            let out = blocked(&html);
            let found = out
                .split_once("style=\"")
                .map(|it| it.1.split('"').next().unwrap());
            found.unwrap_or_default().trim_end_matches(';').to_owned()
        };
        assert_eq!(style("div", "height:0"), "min-height:0");
        assert_eq!(
            style("p", "color:red;HEIGHT: 1px;width:3px"),
            "color:red;width:3px;min-height:1px"
        );
        assert_eq!(style("div", "max-height:0"), "");
        assert_eq!(style("div", "line-height:20px"), "line-height:20px");
        // L'accroche d'une boîte de réception reste cachée, une boîte haute reste montrée.
        assert_eq!(
            style("div", "max-height:0px;overflow:hidden;color:red"),
            "display:none"
        );
        assert_eq!(
            style("div", "height:20px;overflow:hidden"),
            "min-height:20px"
        );
        // Une cellule nulle laisserait la rangée d'après se poser sur son contenu.
        assert_eq!(style("td", "HEIGHT:0PX !important;color:red"), "color:red");
        assert_eq!(style("td", "height:30px"), "height:30px");
        assert_eq!(
            style("div", "max-height:20%;overflow:hidden;color:red"),
            "color:red"
        );
        assert_eq!(
            style("div", "min-height:20px;line-height:1.5"),
            "line-height:1.5;min-height:20px"
        );
        // La dernière valeur valide gagne, et un minimum écrit ne se perd pas.
        for (written, kept) in [
            ("max-height:0;max-height:none;overflow:hidden", ""),
            ("height:0;height:auto;overflow:hidden", ""),
            ("height:0;height:5zz;overflow:hidden", "min-height:5zz"),
            ("height:20px;height:0;overflow:hidden", "display:none"),
            ("height:0;overflow:hidden;overflow:visible", "min-height:0"),
            ("min-height:60px;height:auto", "min-height:60px"),
            ("min-height:60px;height:20px", "min-height:60px"),
            ("min-height:20px;height:60px", "min-height:60px"),
            ("min-height:0;height:100%", "min-height:100%"),
            (
                "height:0;min-height:40px;overflow:hidden",
                "min-height:40px",
            ),
            // Un filet garde sa finesse malgré l'espace qu'il contient.
            (
                "height:2px;overflow:hidden",
                "line-height:2px;min-height:2px",
            ),
            (
                "height:0;border-top:2px solid red;overflow:hidden",
                "border-top:2px solid red;min-height:0",
            ),
            (
                "height:0;padding-bottom:20%;overflow:hidden",
                "padding-bottom:20%;min-height:0",
            ),
            ("height:0;padding:0 9px;overflow:hidden", "display:none"),
            ("height:0;border:0;overflow:hidden", "display:none"),
            ("max-height:1px;overflow:hidden", ""),
        ] {
            assert_eq!(style("div", written), kept, "{written}");
        }
        assert_eq!(style("td", "height:2px"), "height:2px");
        for hidden in [
            "/**/height:0",
            "/*:*/height:0",
            "/*;*/height:0",
            "color:red/*;*/;height:0",
            "//**/*x*/height:0",
            "font-family:'a;height:0",
            "font-family:'a\nb;height:0;'",
            "color:(;height:0",
            "max-/**/height:0",
        ] {
            let kept = style("div", hidden);
            let fixed = kept.split(';').any(|it| {
                let name = it.split(':').next().unwrap().trim().to_ascii_lowercase();
                name == "height" || name == "max-height"
            });
            assert!(!fixed, "{hidden} -> {kept}");
        }
        // Une image garde sa taille, et assainir deux fois ne change rien.
        let image = blocked("<img alt=\"x\" style=\"height:20px;max-height:30px\">");
        assert!(image.contains("height:20px;max-height:30px"), "{image}");
        for cell in [
            "<tr style=\"height:20px\"><td>",
            "<tr><td style=\"height:20px\">",
        ] {
            let kept = blocked(&format!("<table>{cell}x</td></tr></table>"));
            assert!(kept.contains("\"height:20px"), "{kept}");
        }
        let row = blocked("<table><tr style=\"display:block;height:0\"><td>x</td></tr></table>");
        assert!(row.contains("min-height:0"), "{row}");
        for once in [image, row] {
            assert_eq!(blocked(&once), once);
        }
    }

    // --- Cas propres : ce qui doit survivre ---

    #[test]
    fn ordinary_formatting_survives() {
        let out = blocked(
            "<p>Bonjour <strong>Marie</strong>, voici la <em>facture</em>.</p>\
             <table><tr><td>Total</td><td>42 €</td></tr></table>",
        );
        assert!(out.contains("<strong>Marie</strong>"));
        assert!(out.contains("<em>facture</em>"));
        assert!(out.contains("<td>42 €</td>"));
    }

    #[test]
    fn a_link_keeps_its_target_and_gains_a_rel() {
        // La cible doit rester visible : `docs/PRIVACY.md` §6 demande qu'on puisse la lire
        // avant de cliquer, ce qui suppose qu'elle soit encore là.
        let out = blocked(r#"<a href="https://exemple.fr/facture">la facture</a>"#);
        assert!(out.contains("https://exemple.fr/facture"));
        assert!(out.contains("noopener"));
    }

    #[test]
    fn inline_styles_keep_the_formatting_that_cannot_fetch_anything() {
        let out = blocked(
            r#"<p style="color: #333; font-size: 14px; background-image: url(https://pisteur.fr/p.gif)">x</p>"#,
        );
        assert!(out.contains("color"));
        assert!(!out.contains("pisteur.fr"), "sortie : {out}");
        assert!(!out.contains("background-image"), "sortie : {out}");
    }

    #[test]
    fn an_embedded_image_is_kept_because_it_fetches_nothing() {
        let out = blocked(r#"<img src="data:image/png;base64,iVBORw0KGgo=" alt="logo">"#);
        assert!(out.contains("data:image/png"), "sortie : {out}");
    }

    // --- Ce qui doit disparaître ---

    #[test]
    fn scripts_go_with_their_content() {
        let out = blocked("<p>avant</p><script>alert(document.cookie)</script><p>après</p>");
        assert!(!out.contains("script"));
        assert!(
            !out.contains("alert"),
            "le corps du script est resté : {out}"
        );
        assert!(out.contains("avant") && out.contains("après"));
    }

    #[test]
    fn the_forbidden_container_tags_go_with_their_content() {
        for tag in [
            "script", "object", "iframe", "form", "style", "svg", "math", "button", "textarea",
            "video", "audio", "canvas", "applet", "noscript", "select",
        ] {
            let out = blocked(&format!("<{tag}>contenu</{tag}>"));
            assert!(
                !out.contains(&format!("<{tag}")),
                "balise {tag} conservée : {out}"
            );
            assert!(
                !out.contains("contenu"),
                "contenu de {tag} conservé : {out}"
            );
        }
    }

    #[test]
    fn the_forbidden_void_tags_are_removed_and_have_no_content_to_hide_in() {
        // `embed`, `input`, `link`, `meta`, `base`, `source`, `track` et `frame` sont des
        // éléments vides : l'analyseur HTML ne leur donne aucun contenu, donc le texte qui
        // suit un `<embed>` n'est pas *dedans*, il est à côté. Rien ne peut s'y cacher, et
        // c'est la balise seule qu'il faut voir partir.
        for tag in [
            "embed", "input", "link", "meta", "base", "source", "track", "frame",
        ] {
            let out = blocked(&format!(
                r#"<p>avant</p><{tag} src="https://pisteur.fr/x">"#
            ));
            assert!(
                !out.contains(&format!("<{tag}")),
                "balise {tag} conservée : {out}"
            );
            assert!(
                !out.contains("pisteur.fr"),
                "URL de {tag} conservée : {out}"
            );
            assert!(out.contains("avant"));
        }
    }

    #[test]
    fn every_event_handler_attribute_is_removed() {
        for handler in [
            "onclick",
            "onload",
            "onerror",
            "onmouseover",
            "onfocus",
            "onanimationstart",
            "ontoggle",
        ] {
            let out = blocked(&format!(r#"<p {handler}="alert(1)">x</p>"#));
            assert!(!out.contains(handler), "{handler} conservé : {out}");
            assert!(!out.contains("alert"), "charge conservée : {out}");
        }
    }

    #[test]
    fn a_style_block_never_survives_because_its_content_is_not_sanitised() {
        let out = blocked(
            "<style>@import url('https://pisteur.fr/vol.css'); \
             body { background: url(https://pisteur.fr/p.gif) }</style><p>corps</p>",
        );
        assert!(!out.contains("pisteur.fr"), "sortie : {out}");
        assert!(!out.contains("@import"), "sortie : {out}");
        assert!(out.contains("corps"));
    }

    #[test]
    fn remote_image_sources_are_removed_and_counted() {
        let outcome = clean(
            r#"<img src="https://pisteur.fr/pixel.gif" width="1" height="1">
               <img src="http://autre.fr/logo.png">"#,
            Policy::default(),
        );
        assert_eq!(outcome.blocked_images, 2);
        assert!(!outcome.html.contains("pisteur.fr"));
        assert!(!outcome.html.contains("autre.fr"));
        // La balise reste : c'est ce qui permet à l'UI de dire « 2 images bloquées » à
        // l'endroit où elles étaient.
        assert!(outcome.html.contains("<img"));
    }

    #[test]
    fn unblocking_is_a_new_render_and_restores_the_sources() {
        let html = r#"<img src="https://exemple.fr/photo.jpg">"#;
        let allowed = clean(
            html,
            Policy {
                allow_remote_images: true,
                ..Policy::default()
            },
        );
        assert!(allowed.html.contains("https://exemple.fr/photo.jpg"));
        assert_eq!(allowed.blocked_images, 0);

        // Et le défaut n'a pas bougé : rien n'est mémorisé entre deux appels.
        assert_eq!(clean(html, Policy::default()).blocked_images, 1);
    }

    #[test]
    fn relative_urls_are_denied_so_nothing_can_reach_our_own_origin() {
        // La CSP autorise `img-src 'self'` : un chemin relatif atteindrait le démon.
        let out = blocked(r#"<img src="/pixel.gif"><a href="../secret">x</a>"#);
        assert!(!out.contains("pixel.gif"), "sortie : {out}");
        assert!(!out.contains("secret"), "sortie : {out}");
    }

    // --- Entrée hostile : la règle du CLAUDE.md ---

    #[test]
    fn javascript_urls_are_refused_however_they_are_spelled() {
        for url in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "  javascript:alert(1)",
            "java\tscript:alert(1)",
            "java\nscript:alert(1)",
            "java\rscript:alert(1)",
            "java\0script:alert(1)",
            "vbscript:msgbox(1)",
            "livescript:x",
        ] {
            let out = blocked(&format!(r#"<a href="{url}">clic</a>"#));
            assert!(
                !out.to_lowercase().contains("script:") && !out.contains("alert"),
                "URL acceptée : {url:?} → {out}"
            );
        }
    }

    #[test]
    fn a_data_url_is_only_acceptable_as_an_image() {
        // Un document arbitraire déguisé en lien.
        let out = blocked(r#"<a href="data:text/html,<script>alert(1)</script>">clic</a>"#);
        assert!(!out.contains("data:text/html"), "sortie : {out}");

        // Un SVG est un document, pas une image : il peut porter des scripts et des
        // références externes.
        let out = blocked(r#"<img src="data:image/svg+xml,<svg onload=alert(1)>">"#);
        assert!(!out.contains("svg"), "sortie : {out}");
    }

    #[test]
    fn nested_tag_smuggling_does_not_reconstruct_a_script() {
        // Le classique : un assainisseur qui retire « <script> » par remplacement de chaîne
        // laisse « <script> » derrière lui. Une vraie analyse ne s'y laisse pas prendre.
        for hostile in [
            "<scr<script>ipt>alert(1)</script>",
            "<scr<!---->ipt>alert(1)",
            "<<script>script>alert(1)</script>",
            "<img src=x onerror=alert(1)>",
            "<svg><script>alert(1)</script></svg>",
        ] {
            let out = blocked(hostile);
            assert!(
                !out.contains("<script") && !out.contains("onerror"),
                "reconstruit : {hostile:?} → {out}"
            );
        }
    }

    #[test]
    fn malformed_input_produces_output_rather_than_a_panic() {
        for broken in [
            "",
            "<",
            "<p",
            "<p>pas fermé",
            "</p></div></html>",
            "<p class=sans-guillemets>x</p>",
            "<p title=\"guillemet non fermé>x",
            "<a href=>x</a>",
            "<!-- commentaire non fermé",
            "<![CDATA[<script>alert(1)</script>]]>",
            "&lt;script&gt;alert(1)&lt;/script&gt;",
            "&amp;lt;script&amp;gt;",
            "<p>\u{0}\u{1}\u{feff}texte</p>",
            // Ce qu'un octet UTF-8 invalide devient en amont : `mail-parser` décode en
            // remplaçant, donc c'est cette forme-là qui nous arrive, pas la séquence brute.
            "<p>\u{fffd}\u{fffd}texte</p>",
            "<a href=\"https://x.fr/\u{fffd}\">clic</a>",
        ] {
            let out = clean(broken, Policy::default());
            assert!(
                !out.html.contains("<script"),
                "script reconstruit depuis {broken:?} → {}",
                out.html
            );
        }
    }

    #[test]
    fn deep_nesting_does_not_blow_the_stack() {
        // Un message hostile peut être profond de dix mille niveaux ; l'assainisseur doit
        // rendre quelque chose, pas faire tomber le démon.
        let deep = "<div>".repeat(5_000) + "texte" + &"</div>".repeat(5_000);
        let out = clean(&deep, Policy::default());
        assert!(out.html.contains("texte"));
    }

    #[test]
    fn a_huge_document_is_handled_without_special_casing() {
        let big = "<p>ligne</p>".repeat(50_000);
        let out = clean(&big, Policy::default());
        assert!(out.html.len() > 100_000);
    }

    // --- Le détail des schémas, testé à part ---

    #[test]
    fn scheme_detection_matches_what_a_browser_would_do() {
        assert_eq!(scheme_of("https://x").as_deref(), Some("https"));
        assert_eq!(scheme_of("JAVASCRIPT:x").as_deref(), Some("javascript"));
        assert_eq!(scheme_of("java\tscript:x").as_deref(), Some("javascript"));
        assert_eq!(scheme_of("/chemin/relatif").as_deref(), None);
        assert_eq!(scheme_of("sans-schema").as_deref(), None);
        assert_eq!(scheme_of(":vide").as_deref(), None);
        // Un `?` avant le `:` veut dire qu'on était déjà dans une requête, pas un schéma.
        assert_eq!(scheme_of("page?x=1:2").as_deref(), None);
    }

    #[test]
    fn only_real_image_media_types_pass_as_data_urls() {
        assert!(is_image_data_url("data:image/png;base64,AAAA"));
        assert!(is_image_data_url("data:image/gif,AAAA"));
        assert!(!is_image_data_url("data:image/svg+xml,<svg/>"));
        assert!(!is_image_data_url("data:text/html,<b>x</b>"));
        assert!(!is_image_data_url("data:,rien"));
        assert!(is_image_data_url("data:IMAGE/JPEG ;base64,AAAA"));
        // Sans elle, plus aucune image jointe ne se dessine.
        assert!(is_image_data_url("data:image/x-mailview-part;0,"));
        for blank in ["\t", "\n", "\r"] {
            let hidden = format!("data:image/s{blank}vg+xml,<svg/>");
            assert!(!is_image_data_url(&hidden));
            assert!(!blocked(&format!("<img src='{hidden}'>")).contains("data:"));
        }
    }

    /// Le nom permis ne suffit pas : la valeur est jugée aussi, et la déclaration part entière.
    #[test]
    fn a_url_under_an_allowed_property_goes_with_its_declaration_only() {
        for value in [
            "border:1px solid url(http://pisteur.fr/a)",
            "color:URL('http://pisteur.fr/a')",
            "font:12px url( \"http://pisteur.fr/a;b\" )",
            "list-style-type:url(data:image/png;base64,AA//)",
            "width:-webkit-image-set('http://pisteur.fr/a' 1x)",
            "width:src(\"http://pisteur.fr/a\")",
            r"color:\75rl(http://pisteur.fr/a)",
            r"font-family:'\\pisteur.fr\part'",
        ] {
            for html in [
                format!(
                    "<p style=\"{}\">x</p>",
                    format!("margin:1px;{value};padding:2px").replace('"', "&quot;")
                ),
                format!("<p style=\"{}\">x</p>", value.replace('"', "&quot;")),
            ] {
                let out = blocked(&html);
                let lower = out.to_lowercase();
                assert!(
                    !["pisteur", "url(", "base64", "\\"]
                        .iter()
                        .any(|it| lower.contains(it)),
                    "{value} → {out}"
                );
                assert_eq!(
                    html.contains("margin"),
                    out.contains("margin:1px;padding:2px"),
                    "{out}"
                );
            }
        }
    }

    /// Le contrôle inverse : ce qui ressemble sans en être passe tel quel.
    #[test]
    fn a_style_without_a_request_is_left_alone() {
        let style = "color:rgb(1, 2, 3);font-family:'Url; Sans', serif;width:calc(100% - 2px)";
        assert!(matches!(without_css_requests(style), Cow::Borrowed(it) if it == style));
        assert_eq!(declarations("a:'x;y';b:f(;);c"), ["a:'x;y'", "b:f(;)", "c"]);
        // Un guillemet jamais refermé avale la suite : perdue, jamais laissée passer.
        assert_eq!(
            without_css_requests("color:red;font-family:';width:url(x)"),
            "color:red"
        );
    }

    #[test]
    fn no_allowed_style_property_can_carry_a_url() {
        // Le verrou de la règle : la liste blanche des propriétés est ce qui écarte les URL
        // du CSS. Si quelqu'un y ajoute `background`, ce test tombe.
        for porteuse in [
            "background",
            "background-image",
            "list-style-image",
            "list-style",
            "border-image",
            "border-image-source",
            "content",
            "cursor",
            "filter",
            "mask",
            "mask-image",
            "src",
            "behavior",
            "-moz-binding",
        ] {
            assert!(
                !style_properties().contains(porteuse),
                "propriété porteuse d'url() autorisée : {porteuse}"
            );
        }
    }

    #[test]
    fn overlay_properties_are_not_allowed_either() {
        // Superposer du contenu permet de faire lire autre chose que ce qui est affiché.
        for overlay in [
            "position",
            "top",
            "left",
            "right",
            "bottom",
            "z-index",
            "transform",
        ] {
            assert!(
                !style_properties().contains(overlay),
                "propriété de superposition autorisée : {overlay}"
            );
        }
    }

    /// Une marge négative superpose autant qu'une position.
    #[test]
    fn a_negative_margin_goes_and_the_others_stay() {
        for hostile in [
            "margin-top:-40px",
            "margin:0 0 -9px",
            "MARGIN-LEFT : -.5em",
            "margin-top:calc(0px - 40px)",
            "margin-bottom/**/:-4px",
        ] {
            let out = blocked(&format!("<p style=\"color:red;{hostile};width:5px\">x</p>"));
            assert!(!out.to_lowercase().contains("margin"), "{hostile} → {out}");
            assert!(
                out.contains("color:red") && out.contains("width:5px"),
                "{out}"
            );
        }
        // Les puces de Word, et des marges ordinaires.
        let word = "margin-left:36.0pt;text-indent:-18.0pt;margin:0 auto";
        assert!(matches!(without_css_requests(word), Cow::Owned(it) if it == word));
        assert!(blocked(&format!("<p style=\"{word}\">x</p>")).contains("margin:0 auto"));
    }

    #[test]
    fn the_tag_whitelist_and_the_content_stripping_list_do_not_overlap() {
        // Une balise à la fois autorisée et vidée de son contenu serait une contradiction
        // qui se résoudrait silencieusement dans un sens ou dans l'autre.
        for tag in tags() {
            assert!(
                !stripped_with_content().contains(tag),
                "{tag} est à la fois autorisée et supprimée avec son contenu"
            );
        }
    }

    // --- `cid:` : gardé sur demande, sur une image, et nulle part ailleurs ---

    fn with_cid(html: &str) -> Cleaned {
        clean(
            html,
            Policy {
                keep_cid: true,
                ..Policy::default()
            },
        )
    }

    #[test]
    fn a_cid_source_is_removed_unless_asked_for() {
        let html = r#"<img src="cid:logo@exemple.fr" alt="logo">"#;
        let default = clean(html, Policy::default());
        assert!(!default.html.contains("cid:"), "{}", default.html);
        // Pas « bloquée » : rien n'aurait été demandé à personne.
        assert_eq!(default.blocked_images, 0);

        let kept = with_cid(html);
        assert!(
            kept.html.contains(r#"src="cid:logo@exemple.fr""#),
            "{}",
            kept.html
        );
        // Les formes légitimes : casse du schéma, échappement, identifiants d'Outlook.
        for (id, expected) in [
            ("CID:a", "cid:a"),
            ("cid:a%40b", "cid:a%40b"),
            ("cid:image001.png@01D9.AB12", "cid:image001.png@01D9.AB12"),
        ] {
            let out = with_cid(&format!(r#"<img src="{id}">"#)).html;
            assert!(out.contains(&format!(r#"src="{expected}""#)), "{out}");
        }
    }

    #[test]
    fn keeping_cid_opens_nothing_else() {
        // L'identique du défaut sur tout ce qui n'est pas `src="cid:"` d'une image.
        for html in [
            r#"<a href="cid:x">lien</a>"#,
            r#"<a href="CID:x">lien</a>"#,
            r#"<img src="https://pisteur.fr/p.gif">"#,
            r#"<img src="//pisteur.fr/p.gif">"#,
            r#"<img src="/p.gif">"#,
            r#"<img src="data:image/svg+xml,<svg/>">"#,
            r#"<img src="javascript:x">"#,
            r#"<div style="background-image:url(cid:x);background:url(cid:x)">x</div>"#,
            r#"<table background="cid:x"><tr><td background="cid:x">x</td></tr></table>"#,
            r#"<img srcset="cid:x 2x" lowsrc="cid:x">"#,
            r#"<link href="cid:x"><iframe src="cid:x"></iframe><object data="cid:x"></object>"#,
            r#"<blockquote cite="cid:x">x</blockquote>"#,
            r#"<p title="cid: une note">x</p>"#,
        ] {
            assert_eq!(with_cid(html), clean(html, Policy::default()), "{html}");
        }
        // Et le texte d'une infobulle n'a pas été pris pour une URL.
        assert!(
            with_cid(r#"<p title="cid: une note">x</p>"#)
                .html
                .contains("une note")
        );
    }

    #[test]
    fn a_disguised_or_oversized_cid_is_refused() {
        for src in [
            "c\tid:x",
            "c&#10;id:x",
            "&#1;cid:x",
            "cid:",
            "cid: x",
            "cid://pisteur.fr/p.gif",
            "cid:/p.gif",
            "cid:https://pisteur.fr/p.gif",
            "cid:x&#10;https://pisteur.fr",
            "cid:\\\\pisteur.fr\\p.gif",
            "cid:javascript:alert(1)",
            "cid:&quot; onerror=&quot;x",
            "cid:&lt;x&gt;",
            "xcid:x",
        ] {
            let out = with_cid(&format!(r#"<img src="{src}">"#)).html;
            assert!(!out.contains("src="), "{src:?} → {out}");
        }
        let at = |len: usize| with_cid(&format!(r#"<img src="cid:{}">"#, "a".repeat(len))).html;
        assert!(at(MAX_CID).contains("src="));
        assert!(!at(MAX_CID + 1).contains("src="));
    }

    #[test]
    fn a_kept_cid_never_lets_a_remote_host_through() {
        // Tous les schémas, avec les images distantes refusées : un hôte ne sort que par un lien.
        let html = r#"<img src="cid:a"><img src="http://pisteur.fr/1"><img src="ftp://pisteur.fr/2">
            <img src=" https://pisteur.fr/3"><img src="cid:a" srcset="https://pisteur.fr/4">"#;
        let out = with_cid(html);
        assert!(!out.html.contains("pisteur.fr"), "{}", out.html);
        assert_eq!(out.html.matches("cid:a").count(), 2);
        // Idempotent : ressortir ce qui est sorti ne change rien.
        assert_eq!(with_cid(&out.html).html, out.html);
    }

    #[test]
    fn a_kept_cid_is_announced_as_embedded_and_not_as_blocked() {
        use crate::blocks::{Kind, Source, blocks};
        let html = r#"<p>avant</p><img src="cid:logo" alt="logo"><p>après</p>"#;
        let source = |html: &str| {
            blocks(html)
                .into_iter()
                .find_map(|it| match it.kind {
                    Kind::Image { source, .. } => Some(source),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(source(&with_cid(html).html), Some(Source::Embedded));
        assert_eq!(source(&clean(html, Policy::default()).html), None);
    }
}
