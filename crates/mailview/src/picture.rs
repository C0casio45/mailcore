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
        // Tout le reste, SVG compris : un SVG est un document, avec ses références externes.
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
