//! Optional resizing for `read_image` before it builds a data URL.
//!
//! Both previews and originals go through the same validation as other tool
//! images in [`crate::tools::media`].

use std::io::Cursor;

use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::{WebPDecoder, WebPEncoder};
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, Limits};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::constants::tool::image::preview::{
    JPEG_QUALITY, MAX_SIDE, PATCH_BUDGET, PATCH_SIZE, TARGET_BYTES,
};
use crate::constants::tool::image::{MAX_DIMENSION, MAX_ENCODED_BYTES, MAX_PIXELS};
use crate::tools::media::{is_apng, png_chunk};

// Limit concurrent pixel buffers when a model requests several screenshots at once.
static SLOT: Semaphore = Semaphore::const_new(1);

pub(super) async fn prepare(
    bytes: Vec<u8>,
    format: ImageFormat,
    label: String,
    cancel: &CancellationToken,
) -> anyhow::Result<(Vec<u8>, String)> {
    let permit = tokio::select! {
        biased;
        () = cancel.cancelled() => anyhow::bail!("image preview cancelled"),
        permit = SLOT.acquire() => permit?,
    };
    Ok(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        match make_preview(&bytes, format) {
            Some((preview, hint)) => (preview, format!("{label}\n{hint}")),
            None => (bytes, label),
        }
    })
    .await?)
}

fn make_preview(bytes: &[u8], format: ImageFormat) -> Option<(Vec<u8>, String)> {
    // The caller bounds file bytes. Never use a preview to bypass source limits.
    let original_len = base64::encoded_len(bytes.len(), true)?;
    if original_len > MAX_ENCODED_BYTES {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_PIXELS * 4);
    let input = Cursor::new(bytes);
    let mut encoded = Vec::new();
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Only resize the three supported tool image formats"
    )]
    let hint = match format {
        ImageFormat::Png => {
            // The decoder only sees metadata up to IDAT. EXIF can follow it.
            // The encoder drops gAMA. Only the standard sRGB value is safe to omit.
            if is_apng(bytes)
                || png_chunk(bytes, b"eXIf").is_some_and(exif_may_reorient)
                || png_chunk(bytes, b"gAMA").is_some_and(|g| g != 45_455u32.to_be_bytes())
            {
                return None;
            }
            resize(
                PngDecoder::with_limits(input, limits.clone()).ok()?,
                PngEncoder::new(&mut encoded),
                limits,
            )
        }
        ImageFormat::Jpeg => resize(
            JpegDecoder::new(input).ok()?,
            JpegEncoder::new_with_quality(&mut encoded, JPEG_QUALITY),
            limits,
        ),
        ImageFormat::WebP => {
            // Only simple WebP. VP8X can carry separate canvas and frame dimensions.
            if !matches!(bytes.get(12..16), Some(b"VP8 " | b"VP8L")) {
                return None;
            }
            resize(
                WebPDecoder::new(input).ok()?,
                WebPEncoder::new_lossless(&mut encoded),
                limits,
            )
        }
        _ => return None,
    }?;
    preview_fits(encoded.len(), original_len).then_some((encoded, hint))
}

fn resize<D: ImageDecoder, E: ImageEncoder>(
    mut decoder: D,
    mut encoder: E,
    limits: Limits,
) -> Option<String> {
    decoder.set_limits(limits).ok()?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS
        || !matches!(decoder.color_type(), ColorType::Rgb8 | ColorType::Rgba8)
    {
        return None;
    }
    let (pw, ph) = preview_dimensions(w, h);
    if (pw, ph) == (w, h)
        || decoder
            .exif_metadata()
            .ok()?
            .is_some_and(|exif| exif_may_reorient(&exif))
    {
        return None;
    }

    if let Some(profile) = decoder.icc_profile().ok()? {
        // A CMYK source profile would mislabel the decoder's RGB output.
        if profile.get(16..20) != Some(b"RGB ") {
            return None;
        }
        encoder.set_icc_profile(profile).ok()?;
    }
    let image = DynamicImage::from_decoder(decoder).ok()?;
    // Triangle assumes premultiplied alpha, so skip nonopaque images.
    if image
        .as_rgba8()
        .is_some_and(|rgba| rgba.pixels().any(|p| p[3] != 255))
    {
        return None;
    }
    let preview = image.resize_exact(pw, ph, image::imageops::FilterType::Triangle);
    preview.write_with_encoder(encoder).ok()?;
    Some(format!(
        "Image preview: {w}x{h} original, {pw}x{ph} displayed. Map to original pixels: x * {w}/{pw}, y * {h}/{ph}."
    ))
}

/// Whether dropping this EXIF could change how the image is displayed.
fn exif_may_reorient(exif: &[u8]) -> bool {
    if let Some(orientation) = Orientation::from_exif_chunk(exif) {
        return orientation != Orientation::NoTransforms;
    }
    // `None` also covers an unreadable orientation entry. Drop only a valid
    // TIFF header whose bytes cannot contain the orientation tag.
    let tag = match exif.get(..4) {
        Some(b"II*\0") => [0x12, 0x01],
        Some(b"MM\0*") => [0x01, 0x12],
        _ => return true,
    };
    exif.windows(2).any(|pair| pair == tag)
}

fn preview_fits(bytes: usize, original_base64: usize) -> bool {
    base64::encoded_len(bytes, true).is_some_and(|size| size < original_base64.min(TARGET_BYTES))
}

// Codex high detail: fit the longest side, then fit the patch budget.
fn preview_dimensions(w: u32, h: u32) -> (u32, u32) {
    let scale = (f64::from(MAX_SIDE) / f64::from(w.max(h))).min(1.0);
    let w = ((f64::from(w) * scale).round() as u32).max(1);
    let h = ((f64::from(h) * scale).round() as u32).max(1);
    if w.div_ceil(PATCH_SIZE) * h.div_ceil(PATCH_SIZE) <= PATCH_BUDGET {
        return (w, h);
    }
    let (w, h) = (f64::from(w), f64::from(h));
    let patch = f64::from(PATCH_SIZE);
    let mut scale = (patch * patch * f64::from(PATCH_BUDGET) / w / h).sqrt();
    let (x, y) = (w * scale / patch, h * scale / patch);
    scale *= (x.floor() / x).min(y.floor() / y);
    ((w * scale).floor() as u32, (h * scale).floor() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_respects_high_detail_dimensions_and_patch_rounding() {
        assert_eq!(preview_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(preview_dimensions(2560, 1440), (2048, 1152));
        assert_eq!(preview_dimensions(1440, 2560), (1152, 2048));
        assert_eq!(preview_dimensions(2000, 2000), (1600, 1600));
        assert_eq!(preview_dimensions(1920, 1440), (1824, 1368));
        assert_eq!(preview_dimensions(8192, 1), (2048, 1));
    }

    #[test]
    fn preview_must_shrink_the_padded_payload_and_stay_below_target() {
        let raw = TARGET_BYTES / 4 * 3;
        assert!(preview_fits(raw - 3, MAX_ENCODED_BYTES));
        assert!(!preview_fits(raw - 1, MAX_ENCODED_BYTES));
        assert!(!preview_fits(raw, MAX_ENCODED_BYTES));
        assert!(!preview_fits(5, 8));
        assert!(!preview_fits(7, 8));
    }

    #[tokio::test]
    async fn preview_cancels_while_waiting_for_a_slot() {
        let _slot = SLOT.acquire().await.unwrap();
        let cancel = CancellationToken::new();
        let waiting = prepare(Vec::new(), ImageFormat::Png, String::new(), &cancel);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        cancel.cancel();
        assert!(matches!(
            futures::poll!(waiting),
            std::task::Poll::Ready(Err(_))
        ));
    }

    fn patterned_image() -> DynamicImage {
        DynamicImage::ImageRgb8(image::RgbImage::from_fn(4096, 64, |x, y| {
            image::Rgb([x as u8, y as u8, (x ^ y) as u8])
        }))
    }

    #[test]
    fn preview_keeps_extended_webp() {
        let mut simple = Vec::new();
        patterned_image()
            .write_with_encoder(WebPEncoder::new_lossless(&mut simple))
            .unwrap();
        assert!(make_preview(&simple, ImageFormat::WebP).is_some());

        // Add a VP8X canvas (4096 x 64) and a padded XMP chunk to the same still image.
        let xmp = br#"<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"/>"#;
        let mut extended = simple[..12].to_vec();
        extended.extend_from_slice(b"VP8X\x0a\0\0\0\x04\0\0\0\xff\x0f\0\x3f\0\0");
        extended.extend_from_slice(&simple[12..]);
        extended.extend_from_slice(b"XMP ");
        extended.extend_from_slice(&(xmp.len() as u32).to_le_bytes());
        extended.extend_from_slice(xmp);
        extended.resize(extended.len().next_multiple_of(2), 0);
        let size = (extended.len() - 8) as u32;
        extended[4..8].copy_from_slice(&size.to_le_bytes());
        let mut decoder = WebPDecoder::new(Cursor::new(&extended)).unwrap();
        assert_eq!(
            decoder.xmp_metadata().unwrap().as_deref(),
            Some(xmp.as_slice())
        );
        assert!(make_preview(&extended, ImageFormat::WebP).is_none());
    }

    #[test]
    fn preview_keeps_png_with_nonstandard_gamma() {
        let mut bytes = Vec::new();
        patterned_image()
            .write_with_encoder(PngEncoder::new(&mut bytes))
            .unwrap();
        // Valid gAMA chunks with CRC immediately after IHDR, first sRGB then linear.
        bytes.splice(33..33, *b"\0\0\0\x04gAMA\0\0\xb1\x8f\x0b\xfc\x61\x05");
        assert!(make_preview(&bytes, ImageFormat::Png).is_some());
        bytes[41..49].copy_from_slice(b"\0\x01\x86\xa0\x31\xe8\x96\x5f");
        assert!(make_preview(&bytes, ImageFormat::Png).is_none());
    }

    #[test]
    fn preview_skips_transparent_pixels() {
        // Straight-alpha interpolation would leak hidden blue into the visible red.
        let image = image::RgbaImage::from_fn(4096, 64, |x, _| {
            if x % 2 == 0 {
                image::Rgba([255, 0, 0, 255])
            } else {
                image::Rgba([0, 0, 255, 0])
            }
        });
        let mut bytes = Vec::new();
        DynamicImage::ImageRgba8(image)
            .write_with_encoder(PngEncoder::new(&mut bytes))
            .unwrap();
        assert!(make_preview(&bytes, ImageFormat::Png).is_none());
    }

    #[test]
    fn preview_skips_only_exif_that_can_reorient() {
        // Little-endian TIFF with one IFD0 entry: tag, type, count and value.
        let tiff = |entry: &[u8]| [b"II*\0\x08\0\0\0\x01\0".as_slice(), entry, &[0; 4]].concat();
        let rotated = tiff(b"\x12\x01\x03\0\x01\0\0\0\x06\0\0\0");
        let source = patterned_image();
        let mut bytes = Vec::new();
        for (exif, previews, case) in [
            (rotated.clone(), false, "rotated"),
            (tiff(b"\x12\x01\x03\0\x01\0\0\0\x01\0\0\0"), true, "normal"),
            (tiff(b"\x28\x01\x03\0\x01\0\0\0\x02\0\0\0"), true, "no tag"),
            (tiff(b"\x12\x01\x04\0\x01\0\0\0\x06\0\0\0"), false, "LONG"),
            (b"Exif\0\0II*\0".to_vec(), false, "prefixed"),
        ] {
            bytes.clear();
            let mut jpeg = JpegEncoder::new(&mut bytes);
            jpeg.set_exif_metadata(exif.clone()).unwrap();
            source.write_with_encoder(jpeg).unwrap();
            assert_eq!(
                make_preview(&bytes, ImageFormat::Jpeg).is_some(),
                previews,
                "JPEG {case}"
            );

            bytes.clear();
            let mut encoder = PngEncoder::new(&mut bytes);
            encoder.set_exif_metadata(exif.clone()).unwrap();
            source.write_with_encoder(encoder).unwrap();
            assert_eq!(
                make_preview(&bytes, ImageFormat::Png).is_some(),
                previews,
                "PNG {case}"
            );

            // Move the complete chunk, including its CRC, just before IEND.
            let start = bytes.windows(4).position(|w| w == b"eXIf").unwrap() - 4;
            let iend = bytes.len() - 12;
            bytes[start..iend].rotate_left(12 + exif.len());
            assert_eq!(
                make_preview(&bytes, ImageFormat::Png).is_some(),
                previews,
                "PNG {case} after IDAT"
            );
        }

        // Big-endian IFD0 holding only the Exif IFD pointer, as in macOS screenshots.
        assert!(!exif_may_reorient(
            b"MM\0*\0\0\0\x08\0\x01\x87\x69\0\x04\0\0\0\x01\0\0\0\x1a\0\0\0\0"
        ));

        bytes.clear();
        let mut webp = WebPEncoder::new_lossless(&mut bytes);
        webp.set_exif_metadata(rotated).unwrap();
        source.write_with_encoder(webp).unwrap();
        assert!(make_preview(&bytes, ImageFormat::WebP).is_none());
    }

    #[test]
    fn preview_cannot_rescue_oversized_sources() {
        for (w, h) in [(8193, 1), (2048, 2048)] {
            let mut bytes = Vec::new();
            DynamicImage::new_rgb8(w, h)
                .write_with_encoder(PngEncoder::new(&mut bytes))
                .unwrap();
            assert!(make_preview(&bytes, ImageFormat::Png).is_none());
        }
    }
}
