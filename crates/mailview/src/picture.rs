//! Le décodage d'une image : le type par les octets, les dimensions avant les pixels.
//!
//! Une seule porte pour les images jointes **et** celles qu'un message embarque. Un PNG de cent
//! octets peut annoncer 60 000 × 60 000 pixels : on lit l'en-tête, on compare, et rien n'est
//! réservé avant.

use std::io::Cursor;

use image::{DynamicImage, ImageDecoder, ImageReader, Limits, metadata::Orientation};

use crate::{Failure, ImageFormat, MAX_SIDE};

/// Le plus de pixels qu'une image jointe peut porter. Une photo de téléphone en fait 12 à 50
/// millions, 108 pour les capteurs les plus annoncés.
pub(crate) const PIXELS_CAP: u64 = 110_000_000;
/// Le plus grand côté d'un fichier.
const FILE_SIDE_CAP: u32 = 32_768;
/// Ce qu'un décodeur peut réserver.
const ALLOC_CAP: u64 = 480 * 1024 * 1024;

/// Ce que l'en-tête d'une image annonce.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Probe {
    pub format: ImageFormat,
    /// L'orientation que l'appareil a notée, à appliquer.
    pub orientation: Orientation,
    pub pixels: u64,
}

/// Le format, par les octets et par eux seuls.
fn format_of(bytes: &[u8]) -> Result<(ImageFormat, image::ImageFormat), Failure> {
    match image::guess_format(bytes) {
        Ok(it @ image::ImageFormat::Png) => Ok((ImageFormat::Png, it)),
        Ok(it @ image::ImageFormat::Jpeg) => Ok((ImageFormat::Jpeg, it)),
        Ok(it @ image::ImageFormat::Gif) => Ok((ImageFormat::Gif, it)),
        Ok(it @ image::ImageFormat::WebP) => Ok((ImageFormat::WebP, it)),
        Ok(it @ image::ImageFormat::Bmp) => Ok((ImageFormat::Bmp, it)),
        // Tout le reste. Un SVG est un document : il a son module, et `show` seul y mène.
        _ => Err(Failure::Format),
    }
}

/// Ouvre un décodeur, plafonds posés et vérifiés, sans décoder un pixel.
fn open(bytes: &[u8], cap: u64) -> Result<(Probe, impl ImageDecoder + '_), Failure> {
    let (format, inner) = format_of(bytes)?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), inner);
    let mut limits = Limits::default();
    limits.max_image_width = Some(FILE_SIDE_CAP);
    limits.max_image_height = Some(FILE_SIDE_CAP);
    limits.max_alloc = Some(ALLOC_CAP);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|error| refusal(&error))?;
    let (width, height) = decoder.dimensions();
    let pixels = u64::from(width) * u64::from(height);
    if pixels == 0 {
        return Err(Failure::Corrupt);
    }
    if width > FILE_SIDE_CAP
        || height > FILE_SIDE_CAP
        || pixels > cap
        || decoder.total_bytes() > ALLOC_CAP
    {
        return Err(Failure::TooLarge);
    }
    // Un EXIF illisible n'empêche pas de voir la photo.
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let probe = Probe {
        format,
        orientation,
        pixels,
    };
    Ok((probe, decoder))
}

fn refusal(error: &image::ImageError) -> Failure {
    match error {
        image::ImageError::Limits(_) => Failure::TooLarge,
        image::ImageError::Unsupported(_) => Failure::Format,
        _ => Failure::Corrupt,
    }
}

/// Lit l'en-tête d'une image, plafonnée à `cap` pixels.
pub(crate) fn probe(bytes: &[u8], cap: u64) -> Result<Probe, Failure> {
    open(bytes, cap).map(|(probe, _)| probe)
}

/// Décode une image entière, orientation appliquée.
pub(crate) fn decode(bytes: &[u8], cap: u64) -> Result<(ImageFormat, DynamicImage), Failure> {
    let (probe, decoder) = open(bytes, cap)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|error| refusal(&error))?;
    image.apply_orientation(probe.orientation);
    Ok((probe.format, image))
}

/// Une image prête à montrer.
pub(crate) struct Shown {
    pub format: ImageFormat,
    pub original: (u32, u32),
    pub size: (u32, u32),
    pub rgba: Vec<u8>,
}

/// Décode une image jointe et la réduit pour tenir dans `max_side`.
pub(crate) fn show(bytes: &[u8], max_side: u32) -> Result<Shown, Failure> {
    // Ici et pas dans `decode` : ce qu'un message embarque passe par `decode`, et n'est jamais un SVG.
    if format_of(bytes).is_err() && crate::drawing::looks_like(bytes) {
        return crate::drawing::show(bytes, max_side);
    }
    let (format, image) = decode(bytes, PIXELS_CAP)?;
    let original = (image.width(), image.height());
    let side = max_side.clamp(1, MAX_SIDE);
    // `thumbnail` moyenne les pixels qu'il réunit, en entiers : assez beau pour une réduction, et
    // dix fois moins cher qu'un noyau à virgule flottante sur une photo de 48 millions de pixels.
    let fitted = if original.0 > side || original.1 > side {
        image.thumbnail(side, side)
    } else {
        image
    };
    let size = (fitted.width(), fitted.height());
    Ok(Shown {
        format,
        original,
        size,
        rgba: fitted.into_rgba8().into_raw(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const ALL: [image::ImageFormat; 5] = [
        image::ImageFormat::Png,
        image::ImageFormat::Jpeg,
        image::ImageFormat::Gif,
        image::ImageFormat::WebP,
        image::ImageFormat::Bmp,
    ];

    /// Un dégradé, pour qu'un fichier abîmé en son milieu le soit vraiment.
    fn sample(width: u32, height: u32, format: image::ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let image = image::RgbImage::from_fn(width, height, |x, y| {
            let shade = |it: u32| u8::try_from(it % 251).unwrap();
            image::Rgb([shade(x * 3), shade(y * 5), shade(x * y)])
        });
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    /// La somme de contrôle d'un bloc PNG : sans elle, l'en-tête menteur serait refusé pour sa
    /// forme, pas pour sa taille.
    fn crc(bytes: &[u8]) -> [u8; 4] {
        let mut crc = u32::MAX;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        (!crc).to_be_bytes()
    }

    /// Un PNG valide dont l'en-tête annonce d'autres dimensions.
    fn lying_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = sample(8, 8, image::ImageFormat::Png);
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let sum = crc(&png[12..29]);
        png[29..33].copy_from_slice(&sum);
        png
    }

    #[test]
    fn every_format_is_read_by_its_bytes() {
        for format in ALL {
            let shown = show(&sample(90, 30, format), 1000).unwrap();
            assert_eq!(shown.size, (90, 30), "{format:?}, jamais agrandie");
            assert_eq!(shown.rgba.len(), 90 * 30 * 4);
            let shown = show(&sample(90, 30, format), 45).unwrap();
            assert_eq!((shown.size, shown.original), ((45, 15), (90, 30)));
        }
        // Des formats que la bibliothèque sait nommer, et qu'on ne lit pas.
        for other in [&b"II*\0aaaa"[..], b"%PDF-1.7", b"MZ", b""] {
            assert_eq!(show(other, 10).err(), Some(Failure::Format));
        }
        // Un SVG se montre joint, jamais embarqué.
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='2' height='2'/>";
        assert!(show(svg, 10).is_ok());
        assert_eq!(probe(svg, PIXELS_CAP).err(), Some(Failure::Format));
    }

    #[test]
    fn dimensions_are_refused_before_a_pixel_is_allocated() {
        let started = mailbound::ThreadClock::start();
        for (width, height) in [
            (60_000, 60_000),
            (30_000, 30_000),
            (u32::MAX >> 1, 1),
            (1, 40_000),
        ] {
            assert_eq!(
                show(&lying_png(width, height), 100).err(),
                Some(Failure::TooLarge),
                "{width}x{height}"
            );
        }
        assert!(started.elapsed().as_millis() < 500);
        // Le contrôle : le même en-tête réécrit à ses vraies dimensions se lit, donc le refus
        // vient bien de la taille et pas d'une somme fausse.
        assert!(show(&lying_png(8, 8), 100).is_ok());
        // Et une taille permise mais fausse est une image abîmée, pas trop grande.
        assert_eq!(
            show(&lying_png(900, 900), 100).err(),
            Some(Failure::Corrupt)
        );
    }

    #[test]
    fn a_huge_bmp_or_gif_header_is_refused_too() {
        let mut bmp = sample(8, 8, image::ImageFormat::Bmp);
        bmp[18..22].copy_from_slice(&60_000_u32.to_le_bytes());
        bmp[22..26].copy_from_slice(&60_000_u32.to_le_bytes());
        assert_eq!(show(&bmp, 100).err(), Some(Failure::TooLarge));

        let mut gif = sample(8, 8, image::ImageFormat::Gif);
        gif[6..10].copy_from_slice(&[0xff; 4]);
        assert_eq!(show(&gif, 100).err(), Some(Failure::TooLarge));
    }

    /// Tronqué partout, abîmé partout : un verdict à chaque fois, jamais une panique.
    #[test]
    fn damaged_files_never_panic() {
        for format in ALL {
            let good = sample(64, 48, format);
            for len in (0..good.len()).step_by((good.len() / 60).max(1)) {
                let _ = show(&good[..len], 64);
            }
            for at in (0..good.len()).step_by((good.len() / 200).max(1)) {
                for value in [0x00, 0xff, good[at] ^ 0x55] {
                    let mut bad = good.clone();
                    bad[at] = value;
                    let _ = show(&bad, 64);
                }
            }
            assert!(
                show(&good[..good.len() / 3], 64).is_err() || format == image::ImageFormat::Jpeg
            );
        }
    }

    /// Insère un EXIF d'orientation dans un JPEG.
    fn oriented(orientation: u8) -> Vec<u8> {
        let jpeg = sample(60, 20, image::ImageFormat::Jpeg);
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0, 0]);
        let mut out = jpeg[..2].to_vec();
        out.extend_from_slice(&[0xff, 0xe1]);
        out.extend_from_slice(&u16::try_from(exif.len() + 2).unwrap().to_be_bytes());
        out.extend_from_slice(&exif);
        out.extend_from_slice(&jpeg[2..]);
        out
    }

    #[test]
    fn a_photo_is_shown_upright() {
        assert_eq!(show(&oriented(1), 100).unwrap().size, (60, 20));
        let turned = show(&oriented(6), 100).unwrap();
        assert_eq!((turned.size, turned.original), ((20, 60), (20, 60)));
    }
}
