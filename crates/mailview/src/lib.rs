//! # mailview
//!
//! Le rendu fidèle d'un mail HTML en image, et le décodage d'une image jointe — tous deux dans un
//! **processus enfant** borné, parce que leurs entrées sont écrites par des inconnus.
//!
//! ## Un enfant, comme pour les PDF
//!
//! Un moteur de mise en page et cinq décodeurs d'images font beaucoup de code pour des octets
//! hostiles. Rien de tout ça ne tourne dans la coquille : l'enfant est **le même exécutable**,
//! relancé avec [`CHILD_FLAG`], sous une borne de mémoire posée par le système avant que la
//! première requête ne lui soit écrite ([`mailbound`]) et sous un budget de temps processeur. Il
//! ne reçoit pas le jeton du démon — son environnement est une liste blanche —, n'ouvre ni SQLite
//! ni fichier hors des polices du système, et ne sait pas parler au réseau.
//!
//! ## Ce qui tient « zéro requête »
//!
//! 1. le HTML passe **toujours** par [`mailhtml::clean`], dans l'enfant, sans drapeau pour s'en
//!    passer. Rien ne retouche ensuite sa sortie comme du texte ;
//! 2. le moteur demande ses ressources à un fournisseur qui n'en sert que deux sortes — une image
//!    `data:` matricielle, une partie `cid:` donnée par l'appelant — et refuse le reste ;
//! 3. aucun client HTTP n'est dans l'arbre de dépendances : `xtask/tests/reseau.rs`.
//!
//! ## Pour l'appelant
//!
//! [`Viewer`] bloque : il s'appelle depuis un **fil de travail**, jamais celui de l'interface.
//! Tout échec veut dire « montre la vue texte » ; aucun ne panique.

#![forbid(unsafe_code)]

mod child;
mod columns;
mod contrast;
mod drawing;
#[doc(hidden)]
pub mod engine;
mod legacy;
mod lengths;
mod parent;
mod picture;
mod wire;

use std::fmt;

pub use parent::{Limits, Viewer};

/// Le drapeau qui fait de cet exécutable un enfant de rendu.
pub const CHILD_FLAG: &str = "--mailcore-view";

/// La hauteur d'une bande, en pixels de l'image. Les cartes graphiques acceptent au moins 2048.
pub const BAND_HEIGHT: u32 = 2048;

/// La largeur maximale d'une image rendue, en pixels.
pub const MAX_WIDTH: u32 = 4096;

/// Le nombre maximal de pixels d'un rendu, toutes bandes comprises : 160 Mo de RGBA. Au-delà, le
/// bas du message est coupé et [`Rendered::truncated`] le dit.
pub const MAX_PIXELS: u64 = 40_000_000;

/// Le plus grand côté qu'une image jointe décodée peut demander.
pub const MAX_SIDE: u32 = 4096;

/// **À appeler en première ligne de `main`**, avant toute analyse d'arguments.
///
/// Si l'exécutable a été lancé en enfant de rendu, sert le parent et **termine le processus**.
pub fn dispatch() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(CHILD_FLAG)) {
        std::process::exit(child::run());
    }
}

/// Une partie du message désignée par `cid:`.
#[derive(Clone)]
pub struct InlinePart {
    /// Le `Content-ID`, avec ou sans chevrons.
    pub cid: String,
    /// Les octets décodés de la partie. Ce qu'ils sont se décide sur eux, jamais sur un type
    /// annoncé.
    pub bytes: Vec<u8>,
}

/// Un corps HTML à rendre.
#[derive(Clone)]
pub struct RenderRequest {
    /// Le HTML du message, **brut** : l'enfant l'assainit lui-même.
    pub html: String,
    /// Les images embarquées que l'appelant accepte de montrer.
    pub parts: Vec<InlinePart>,
    /// La largeur de mise en page, en pixels CSS — des points `egui`.
    pub width: u32,
    /// Pixels de l'image par pixel CSS — `pixels_per_point` d'`egui`. Bornée à 0,5–4.
    pub scale: f32,
}

/// Un message rendu. **Toutes les mesures sont en pixels de l'image**, donc à diviser par
/// [`Rendered::scale`] pour des points.
#[derive(Clone)]
pub struct Rendered {
    /// La largeur de l'image. Au moins `width × scale` ; davantage quand le message déborde, et
    /// c'est alors à l'appelant de le faire défiler de côté ou de le réduire.
    pub width: u32,
    /// La hauteur totale, somme de celles des bandes.
    pub height: u32,
    /// L'échelle appliquée.
    pub scale: f32,
    /// L'image, de haut en bas. Chaque bande a la largeur [`Rendered::width`].
    pub bands: Vec<Band>,
    /// Les liens, dans l'ordre du document.
    pub links: Vec<Link>,
    /// Les images que le message demande et qui ne sont pas montrées, quelle qu'en soit la raison.
    pub images_missing: u32,
    /// Parmi elles, celles qui viendraient d'un serveur. Aucune n'a été demandée.
    pub images_remote: u32,
    /// Le bas du message a été coupé à [`MAX_PIXELS`].
    pub truncated: bool,
}

/// Une tranche horizontale du rendu.
#[derive(Clone)]
pub struct Band {
    /// Son haut, dans l'image entière.
    pub y: u32,
    /// Sa hauteur, au plus [`BAND_HEIGHT`].
    pub height: u32,
    /// Du RGBA 8 bits **opaque** — le fond est blanc —, ligne à ligne, sans bourrage :
    /// `largeur × hauteur × 4` octets.
    pub rgba: Vec<u8>,
}

/// Un lien et les rectangles où il se clique — un par ligne de texte.
#[derive(Clone, PartialEq, Eq)]
pub struct Link {
    /// La cible, normalisée : `http:`, `https:` ou `mailto:`, et rien d'autre.
    pub url: String,
    /// Ses rectangles, jamais vides, jamais hors de l'image.
    pub rects: Vec<Rect>,
}

/// Un rectangle, en pixels de l'image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    /// Le bord gauche.
    pub x: u32,
    /// Le bord haut.
    pub y: u32,
    /// La largeur.
    pub width: u32,
    /// La hauteur.
    pub height: u32,
}

/// Une image jointe à décoder.
#[derive(Clone)]
pub struct ImageRequest {
    /// Les octets de la pièce jointe.
    pub bytes: Vec<u8>,
    /// Le plus grand côté voulu, en pixels. L'image est réduite pour y tenir, jamais agrandie.
    /// Bornée à [`MAX_SIDE`].
    pub max_side: u32,
}

/// Une image décodée.
#[derive(Clone)]
pub struct Picture {
    /// La largeur rendue.
    pub width: u32,
    /// La hauteur rendue.
    pub height: u32,
    /// La largeur du fichier, l'orientation appliquée.
    pub original_width: u32,
    /// La hauteur du fichier, l'orientation appliquée.
    pub original_height: u32,
    /// Ce que les octets disent être.
    pub format: ImageFormat,
    /// Du RGBA 8 bits à **alpha non prémultiplié**, `largeur × hauteur × 4` octets.
    pub rgba: Vec<u8>,
}

/// Les formats d'image lus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ImageFormat {
    /// PNG.
    Png,
    /// JPEG.
    Jpeg,
    /// GIF, première image seulement.
    Gif,
    /// WebP, première image seulement.
    WebP,
    /// BMP.
    Bmp,
    /// SVG, dessiné. **Une pièce jointe seulement** : une image embarquée n'en est jamais un.
    Svg,
}

/// Pourquoi il n'y a pas d'image. Chaque phrase se montre telle quelle.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, serde::Serialize, serde::Deserialize,
)]
pub enum Failure {
    /// L'enfant n'a pas pu être lancé.
    #[error("Le programme d'affichage n'a pas pu démarrer.")]
    Spawn,
    /// Le système ne sait pas borner la mémoire de l'enfant : rien ne tourne sans cette borne.
    #[error("Ce système ne permet pas de borner le programme d'affichage.")]
    Bound,
    /// Le contenu a demandé trop de temps.
    #[error("Ce contenu demande trop de temps à afficher.")]
    Timeout,
    /// L'enfant est mort — mémoire, pile, panique.
    #[error("Ce contenu a fait échouer le programme d'affichage.")]
    Died,
    /// L'enfant a répondu autre chose que ce qui lui était demandé.
    #[error("Le programme d'affichage a donné une réponse inattendue.")]
    Protocol,
    /// L'entrée dépasse ce qui est accepté.
    #[error("Ce contenu est trop volumineux pour être affiché.")]
    TooLarge,
    /// Le HTML est imbriqué au-delà de ce qu'un mail demande.
    #[error("Cette mise en page est trop complexe.")]
    TooComplex,
    /// Les octets ne sont pas une image d'un format lu.
    #[error("Ce format d'image n'est pas pris en charge.")]
    Format,
    /// L'image est abîmée.
    #[error("Cette image est endommagée.")]
    Corrupt,
}

impl Failure {
    /// Un code pour le journal, sans rien du message.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Spawn => "lancement",
            Self::Bound => "borne",
            Self::Timeout => "delai",
            Self::Died => "mort",
            Self::Protocol => "protocole",
            Self::TooLarge => "taille",
            Self::TooComplex => "complexite",
            Self::Format => "format",
            Self::Corrupt => "abimee",
        }
    }
}

// `Debug` à la main : un `{:?}` de ces types finirait au journal, et ils portent le contenu d'un
// message. Des tailles seulement.
macro_rules! sizes_only {
    ($($name:ident { $($label:literal: $value:expr),* $(,)? } as $it:ident;)*) => {$(
        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let $it = self;
                f.debug_struct(stringify!($name))$(.field($label, &$value))*.finish_non_exhaustive()
            }
        }
    )*};
}
sizes_only! {
    InlinePart { "octets": it.bytes.len() } as it;
    RenderRequest { "html": it.html.len(), "parties": it.parts.len(), "largeur": it.width, "echelle": it.scale } as it;
    Rendered { "largeur": it.width, "hauteur": it.height, "liens": it.links.len(), "coupe": it.truncated } as it;
    Band { "y": it.y, "hauteur": it.height } as it;
    Link { "rectangles": it.rects.len() } as it;
    ImageRequest { "octets": it.bytes.len(), "cote": it.max_side } as it;
    Picture { "largeur": it.width, "hauteur": it.height, "format": it.format } as it;
}
