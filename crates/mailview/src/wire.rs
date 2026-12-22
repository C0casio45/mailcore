//! Le protocole entre le parent et l'enfant.
//!
//! Une trame est une longueur sur quatre octets, un en-tête JSON, puis des octets bruts dont
//! l'en-tête permet de calculer la taille. **La réponse de l'enfant est une entrée hostile** : il
//! vient de lire un message écrit par un inconnu. Le parent ne réserve donc jamais une taille
//! annoncée sans l'avoir plafonnée, et la longueur d'une image se **calcule** — largeur × hauteur
//! × 4 —, elle ne se lit pas.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    BAND_HEIGHT, Band, Failure, ImageFormat, Link, MAX_PIXELS, MAX_SIDE, MAX_WIDTH, Picture, Rect,
    Rendered,
};

/// Le HTML le plus long accepté. Les images `data:` y sont comprises.
pub(crate) const HTML_CAP: usize = 24 * 1024 * 1024;
/// Le total des parties `cid:`, et la plus grosse image jointe.
pub(crate) const BYTES_CAP: usize = 64 * 1024 * 1024;
/// Le nombre de parties `cid:`.
pub(crate) const PARTS_CAP: usize = 256;
/// Le nombre de liens rendus.
pub(crate) const LINKS_CAP: usize = 4_000;
/// Le nombre de rectangles, tous liens confondus.
pub(crate) const RECTS_CAP: usize = 16_000;
/// La cible la plus longue. Un lien plus long n'est pas cliquable.
pub(crate) const URL_CAP: usize = 8 * 1024;
/// Le total des cibles.
pub(crate) const URLS_CAP: usize = 1024 * 1024;
/// L'en-tête le plus long, dans les deux sens. Les plafonds ci-dessus y tiennent.
const HEADER_CAP: usize = 8 * 1024 * 1024;

/// Ce que le parent demande.
#[derive(Serialize, Deserialize)]
pub(crate) enum Ask {
    Render {
        seq: u64,
        html: usize,
        /// L'identifiant et la longueur de chaque partie.
        parts: Vec<(String, usize)>,
        width: u32,
        scale: f32,
    },
    Decode {
        seq: u64,
        bytes: usize,
        max_side: u32,
    },
}

/// Ce que l'enfant répond.
#[derive(Serialize, Deserialize)]
pub(crate) enum Answer {
    Rendered {
        seq: u64,
        width: u32,
        height: u32,
        links: Vec<(String, Vec<Rect>)>,
        images_missing: u32,
        images_remote: u32,
        truncated: bool,
    },
    Picture {
        seq: u64,
        width: u32,
        height: u32,
        original_width: u32,
        original_height: u32,
        format: ImageFormat,
    },
    Refused {
        seq: u64,
        failure: Failure,
    },
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Écrit un en-tête.
pub(crate) fn write_header(out: &mut impl Write, header: &impl Serialize) -> io::Result<()> {
    let json = serde_json::to_vec(header)?;
    let len = u32::try_from(json.len())
        .ok()
        .filter(|_| json.len() <= HEADER_CAP)
        .ok_or_else(|| invalid("en-tête trop long"))?;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(&json)
}

/// Lit un en-tête. `None` à la fin propre du flux.
pub(crate) fn read_header<T: DeserializeOwned>(input: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < len.len() {
        match input.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    let len = usize::try_from(u32::from_le_bytes(len)).map_err(|_| invalid("en-tête trop long"))?;
    let json = read_bytes(input, len, HEADER_CAP)?;
    serde_json::from_slice(&json).map(Some).map_err(Into::into)
}

/// Lit exactement `len` octets, au plus `cap`. La mémoire suit ce qui **arrive**, pas ce qui est
/// annoncé : une longueur de 60 Mio suivie de rien n'en réserve pas 60.
pub(crate) fn read_bytes(input: &mut impl Read, len: usize, cap: usize) -> io::Result<Vec<u8>> {
    if len > cap {
        return Err(invalid("longueur au-delà du plafond"));
    }
    let mut out = Vec::with_capacity(len.min(1024 * 1024));
    let limit = u64::try_from(len).map_err(|_| invalid("longueur"))?;
    input.take(limit).read_to_end(&mut out)?;
    if out.len() == len {
        Ok(out)
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

/// La taille en octets d'une image RGBA.
pub(crate) fn rgba_len(width: u32, height: u32) -> Option<usize> {
    usize::try_from(u64::from(width) * u64::from(height))
        .ok()?
        .checked_mul(4)
}

/// La largeur de l'image demandée, en pixels.
pub(crate) fn canvas_width(width: u32, scale: f32) -> u32 {
    // Bornée des deux côtés : la conversion ne peut ni déborder ni perdre le signe.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pixels = (f64::from(width) * f64::from(scale)).round() as u32;
    pixels.clamp(1, MAX_WIDTH)
}

/// Ce que l'enfant a pu rendre d'autre qu'une image attendue : un refus motivé, ou un mensonge.
fn bad(error: &io::Error) -> Failure {
    match error.kind() {
        // Un flux coupé est un enfant mort ; tout le reste est une réponse qui ne se lit pas.
        io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe => Failure::Died,
        _ => Failure::Protocol,
    }
}

/// Lit la réponse à une demande de rendu. **Fonction pure du flux** : les tests y mettent les
/// mensonges d'un enfant sans lancer de processus.
pub(crate) fn read_rendered(
    input: &mut impl Read,
    expected_seq: u64,
    asked_width: u32,
    scale: f32,
) -> Result<Rendered, Failure> {
    let answer = read_header::<Answer>(input)
        .map_err(|error| bad(&error))?
        .ok_or(Failure::Died)?;
    let (width, height, raw_links, images_missing, images_remote, truncated) = match answer {
        Answer::Rendered {
            seq,
            width,
            height,
            links,
            images_missing,
            images_remote,
            truncated,
        } if seq == expected_seq => (
            width,
            height,
            links,
            images_missing,
            images_remote,
            truncated,
        ),
        Answer::Refused { seq, failure } if seq == expected_seq => return Err(failure),
        _ => return Err(Failure::Protocol),
    };
    let honest = width >= canvas_width(asked_width, scale)
        && width <= MAX_WIDTH
        && height > 0
        && u64::from(width) * u64::from(height) <= MAX_PIXELS;
    if !honest {
        return Err(Failure::Protocol);
    }
    let links = check_links(raw_links, width, height)?;

    let mut bands = Vec::new();
    let mut y = 0;
    while y < height {
        let tall = (height - y).min(BAND_HEIGHT);
        let len = rgba_len(width, tall).ok_or(Failure::Protocol)?;
        let rgba = read_bytes(input, len, len).map_err(|error| bad(&error))?;
        bands.push(Band {
            y,
            height: tall,
            rgba,
        });
        y += tall;
    }
    Ok(Rendered {
        width,
        height,
        scale,
        bands,
        links,
        images_missing,
        images_remote,
        truncated,
    })
}

/// Vrai pour une cible que l'interface peut proposer d'ouvrir.
///
/// En ASCII seulement : une adresse normalisée l'est toujours, et le reste — caractères de sens,
/// lettres d'un autre alphabet — ferait lire un autre hôte que celui qui s'ouvre.
pub(crate) fn acceptable_url(url: &str) -> bool {
    url.len() <= URL_CAP
        && url.is_ascii()
        && ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| url.starts_with(scheme))
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Revérifie les liens : c'est l'enfant qui les a filtrés, et c'est lui qu'on ne croit pas.
fn check_links(
    raw: Vec<(String, Vec<Rect>)>,
    width: u32,
    height: u32,
) -> Result<Vec<Link>, Failure> {
    let rects: usize = raw.iter().map(|(_, rects)| rects.len()).sum();
    let urls: usize = raw.iter().map(|(url, _)| url.len()).sum();
    if raw.len() > LINKS_CAP || rects > RECTS_CAP || urls > URLS_CAP {
        return Err(Failure::Protocol);
    }
    raw.into_iter()
        .map(|(url, rects)| {
            let inside = rects.iter().all(|r| {
                r.width > 0
                    && r.height > 0
                    && r.x.checked_add(r.width).is_some_and(|right| right <= width)
                    && r.y
                        .checked_add(r.height)
                        .is_some_and(|bottom| bottom <= height)
            });
            if acceptable_url(&url) && inside {
                Ok(Link { url, rects })
            } else {
                Err(Failure::Protocol)
            }
        })
        .collect()
}

/// Lit la réponse à une demande de décodage.
pub(crate) fn read_picture(
    input: &mut impl Read,
    expected_seq: u64,
    max_side: u32,
) -> Result<Picture, Failure> {
    let answer = read_header::<Answer>(input)
        .map_err(|error| bad(&error))?
        .ok_or(Failure::Died)?;
    match answer {
        Answer::Picture {
            seq,
            width,
            height,
            original_width,
            original_height,
            format,
        } if seq == expected_seq => {
            let side = max_side.min(MAX_SIDE);
            if width == 0 || height == 0 || width > side || height > side {
                return Err(Failure::Protocol);
            }
            let len = rgba_len(width, height).ok_or(Failure::Protocol)?;
            let rgba = read_bytes(input, len, len).map_err(|error| bad(&error))?;
            Ok(Picture {
                width,
                height,
                original_width,
                original_height,
                format,
                rgba,
            })
        }
        Answer::Refused { seq, failure } if seq == expected_seq => Err(failure),
        _ => Err(Failure::Protocol),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SEQ: u64 = 7;

    /// Une réponse de rendu, à fausser champ par champ.
    fn rendered(
        width: u32,
        height: u32,
        links: Vec<(String, Vec<Rect>)>,
        pixels: usize,
    ) -> Result<Rendered, Failure> {
        let mut out = Vec::new();
        let answer = Answer::Rendered {
            seq: SEQ,
            width,
            height,
            links,
            images_missing: 0,
            images_remote: 0,
            truncated: false,
        };
        write_header(&mut out, &answer).unwrap();
        out.resize(out.len() + pixels, 0xff);
        read_rendered(&mut out.as_slice(), SEQ, 10, 1.0)
    }

    fn link(url: &str, x: u32, y: u32, width: u32, height: u32) -> Vec<(String, Vec<Rect>)> {
        vec![(
            url.to_owned(),
            vec![Rect {
                x,
                y,
                width,
                height,
            }],
        )]
    }

    #[test]
    fn an_honest_answer_is_read_in_bands() {
        let links = link("https://x.invalid/", 0, 0, 10, 5);
        let page = rendered(10, 5_000, links, 10 * 5_000 * 4).unwrap();
        let bands: Vec<_> = page.bands.iter().map(|b| (b.y, b.height)).collect();
        assert_eq!(bands, [(0, 2_048), (2_048, 2_048), (4_096, 904)]);
        assert_eq!(page.links.len(), 1);
    }

    #[test]
    fn a_lying_size_is_refused_without_waiting_for_pixels() {
        // Aucun pixel ne suit : un `Died` dirait qu'on a cru la taille et tenté de lire.
        for (width, height) in [
            (0, 1),
            (10, 0),
            (9, 10),
            (MAX_WIDTH + 1, 1),
            (u32::MAX, u32::MAX),
            (4_000, 20_000),
        ] {
            assert_eq!(
                rendered(width, height, Vec::new(), 0).err(),
                Some(Failure::Protocol),
                "{width}x{height}"
            );
        }
        // Le contrôle : une taille permise dont les pixels manquent est un enfant mort.
        assert_eq!(rendered(10, 10, Vec::new(), 399).err(), Some(Failure::Died));
        assert!(rendered(10, 10, Vec::new(), 400).is_ok());
    }

    #[test]
    fn a_lying_link_is_refused() {
        for bad in [
            link("javascript:alert(1)", 0, 0, 1, 1),
            link("file:///C:/x", 0, 0, 1, 1),
            link("https://x.invalid/\nHost: y", 0, 0, 1, 1),
            link("https://x.invalid/\u{202e}dilavni.y", 0, 0, 1, 1),
            link("https://b\u{430}nque.invalid/", 0, 0, 1, 1),
            link(&format!("https://{}", "a".repeat(URL_CAP)), 0, 0, 1, 1),
            link("https://x.invalid/", 5, 0, 6, 1),
            link("https://x.invalid/", u32::MAX, 0, 2, 1),
            link("https://x.invalid/", 0, 0, 0, 1),
            vec![link("https://x.invalid/", 0, 0, 1, 1).remove(0); LINKS_CAP + 1],
            vec![link(&format!("https://{}", "a".repeat(8_000)), 0, 0, 1, 1).remove(0); 200],
        ] {
            assert_eq!(rendered(10, 10, bad, 400).err(), Some(Failure::Protocol));
        }
        assert!(rendered(10, 10, link("mailto:a@x.invalid", 0, 0, 10, 10), 400).is_ok());
    }

    #[test]
    fn a_header_is_capped_before_it_is_read() {
        let mut huge = u32::MAX.to_le_bytes().to_vec();
        huge.extend_from_slice(b"{}");
        let read = |mut bytes: &[u8]| read_rendered(&mut bytes, SEQ, 10, 1.0).err();
        assert_eq!(read(&huge), Some(Failure::Protocol));
        assert_eq!(read(b""), Some(Failure::Died));
        assert_eq!(read(b"\x01\0"), Some(Failure::Died));
        assert_eq!(read(b"\x04\0\0\0nope"), Some(Failure::Protocol));
        assert_eq!(read(b"\x09\0\0\0{}"), Some(Failure::Died));
    }

    /// La mémoire suit ce qui arrive : une longueur permise suivie de rien n'est pas réservée.
    #[test]
    fn an_announced_length_reserves_nothing() {
        struct Counting(usize);
        impl Read for Counting {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0 = self.0.max(buf.len());
                Ok(0)
            }
        }
        let mut input = Counting(0);
        assert!(read_bytes(&mut input, BYTES_CAP, BYTES_CAP).is_err());
        assert!(input.0 <= 1024 * 1024, "{} octets offerts", input.0);
        assert!(read_bytes(&mut &b"abc"[..], 4, 3).is_err());
        assert_eq!(read_bytes(&mut &b"abcd"[..], 3, 3).unwrap(), b"abc");
    }

    /// La réponse d'avant ne passe pas pour celle d'après.
    #[test]
    fn an_answer_to_another_question_is_refused() {
        for seq in [SEQ - 1, SEQ, SEQ + 1] {
            let mut out = Vec::new();
            let failure = Failure::TooComplex;
            write_header(&mut out, &Answer::Refused { seq, failure }).unwrap();
            let expected = if seq == SEQ {
                Failure::TooComplex
            } else {
                Failure::Protocol
            };
            let mut input = out.as_slice();
            assert_eq!(read_picture(&mut input, SEQ, 9).err(), Some(expected));
        }
    }

    #[test]
    fn a_picture_larger_than_asked_is_refused() {
        let read = |width, height, pixels: usize| {
            let mut out = Vec::new();
            let answer = Answer::Picture {
                seq: SEQ,
                width,
                height,
                original_width: 1,
                original_height: 1,
                format: ImageFormat::Png,
            };
            write_header(&mut out, &answer).unwrap();
            out.resize(out.len() + pixels, 0);
            read_picture(&mut out.as_slice(), SEQ, 9).err()
        };
        assert_eq!(read(9, 9, 324), None);
        assert_eq!(read(10, 9, 360), Some(Failure::Protocol));
        assert_eq!(read(0, 9, 0), Some(Failure::Protocol));
        assert_eq!(read(9, 9, 323), Some(Failure::Died));
    }
}
