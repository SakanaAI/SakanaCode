//! Central validation for images a tool returns.
//!
//! A tool (native or wasm) hands back an image as a `data:` URL string. That
//! string is never trusted: an external URL from a network-disabled wasm tool
//! would cause WebView egress if rendered, and a compressed image can decode to
//! unbounded dimensions. Every image therefore passes through [`validate`]
//! before it reaches the model, an event, the transcript, or a frontend.
//!
//! Validation enforces a `data:image` scheme, an allowlisted MIME (PNG, JPEG,
//! or WebP), valid base64, and bounds on both encoded size and decoded pixel
//! dimensions. It returns a canonical
//! re-emitted data URL plus [`MediaMeta`] — MIME, sizes, dimensions, and a
//! SHA-256 digest — so the image can be audited and inspected by middleware
//! without carrying the bytes.

use std::io::Cursor;

use base64::Engine as _;
use image::codecs::jpeg::{JpegDecoder, JpegEncoder};
use image::codecs::png::{PngDecoder, PngEncoder};
use image::codecs::webp::{WebPDecoder, WebPEncoder};
use image::metadata::Orientation;
use image::{ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, Limits};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::constants::tool::image::preview::{
    JPEG_QUALITY, MAX_SIDE, PATCH_BUDGET, PATCH_SIZE, TARGET_BYTES,
};
use crate::constants::tool::image::{
    MAX_DECODED_BYTES, MAX_DIMENSION, MAX_ENCODED_BYTES, MAX_PIXELS, MAX_TOOL_IMAGES,
};
use crate::sliceutils::find_subslice;

// The TypeScript binding for the wire form is generated from
// `protocol/middleware-api.v0.json`; this internal type is not ts-exported so
// the two cannot race to write the same file.

/// Auditable metadata for one validated tool image — everything needed to log
/// or inspect it without holding the bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaMeta {
    /// The validated MIME type, e.g. `"image/png"`.
    pub mime: String,
    /// Length of the base64 payload, in bytes.
    pub encoded_bytes: u32,
    /// Length of the decoded image, in bytes.
    pub decoded_bytes: u32,
    pub width: u32,
    pub height: u32,
    /// Lowercase hex SHA-256 of the decoded bytes — a stable identity for
    /// dedup and audit.
    pub sha256: String,
}

/// A tool image that passed [`validate`]: a canonical data URL safe to hand to
/// the model and the GUI, plus its auditable [`MediaMeta`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputImage {
    pub data_url: String,
    pub meta: MediaMeta,
}

/// One image a tool produced, carried through the conversation as a typed
/// attachment: its origin (the `call_id` of the tool result it belongs to), its
/// audit [`MediaMeta`], and the validated bytes.
///
/// The metadata is persisted (a durable audit record of what the model was
/// shown); the `data_url` is not — it is multi-megabyte and is re-derivable
/// only within the live session, and is lowered into a provider image part at
/// the request boundary (see `Message::to_response_items`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutputAttachment {
    /// The id of the tool call this media belongs to.
    pub call_id: String,
    /// Validated `data:` URL. Live-only — never persisted or sent as-is.
    #[serde(skip)]
    pub data_url: String,
    pub meta: MediaMeta,
}

impl ToolOutputAttachment {
    pub fn from_validated<S: Into<String>>(call_id: S, image: ToolOutputImage) -> Self {
        Self {
            call_id: call_id.into(),
            data_url: image.data_url,
            meta: image.meta,
        }
    }

    /// The byte weight this attachment holds in live memory (its data URL).
    pub fn live_bytes(&self) -> usize {
        self.data_url.len()
    }
}

/// Why a tool image was rejected. Carried into the in-band notice so the model
/// learns what it did not receive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reject {
    NotDataUrl,
    UnsupportedMime,
    BadBase64,
    TooLargeEncoded,
    TooLargeDecoded,
    Undecodable,
    MimeMismatch,
    Animated,
    TooLargeDimensions { width: u32, height: u32 },
    TooManyPixels { width: u32, height: u32 },
}

impl Reject {
    const fn reason(&self) -> &'static str {
        match self {
            Self::NotDataUrl => "not a data:image URL (external URLs are never fetched)",
            Self::UnsupportedMime => {
                "unsupported image type (only PNG, JPEG, and WebP are accepted)"
            }
            Self::BadBase64 => "invalid base64",
            Self::TooLargeEncoded => "encoded payload too large",
            Self::TooLargeDecoded => "decoded image too large",
            Self::Undecodable => "not a decodable image",
            Self::MimeMismatch => "declared type does not match the image bytes",
            Self::Animated => "animated PNG (APNG) is not supported",
            Self::TooLargeDimensions { .. } => "image dimensions too large",
            Self::TooManyPixels { .. } => "image has too many pixels",
        }
    }
}

/// The 8-byte PNG file signature.
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];

/// Whether a PNG is animated (carries an `acTL` chunk before the first `IDAT`).
///
/// Parses the chunk structure rather than scanning the whole byte stream: the
/// 4-byte tag `acTL` can legally appear inside another chunk's data or the
/// compressed pixels, so a naive substring search would reject valid static
/// PNGs. We walk length-prefixed chunks and match only a real `acTL` chunk
/// type, stopping at `IDAT`/`IEND` (an animation control must precede the image
/// data). Non-PNG bytes return false — the format check downstream rejects
/// those. APNG is refused because only the first frame would ever be shown.
pub(super) fn is_apng(bytes: &[u8]) -> bool {
    png_chunk(bytes, b"acTL").is_some()
}

/// Stop at IDAT for animation control. EXIF can also follow the image data.
pub(super) fn png_chunk<'a>(bytes: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let mut chunks = bytes.strip_prefix(&PNG_SIGNATURE)?;
    while let Some(header) = chunks.get(..8) {
        let length = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        match &header[4..] {
            // A truncated payload still counts as present for the APNG guard.
            tag if tag == kind => return Some(chunks[8..].get(..length).unwrap_or_default()),
            b"IDAT" if kind == b"acTL" => return None,
            b"IEND" => return None,
            _ => {}
        }
        // Skip the length, type, payload and CRC.
        chunks = chunks.get(length.checked_add(12)?..)?;
    }
    None
}

/// Validate one tool-provided image string.
///
/// Accept PNG, JPEG, and WebP without converting the image. Dimensions are
/// read from the header, not by decoding the full image, so a decompression
/// bomb cannot force a large allocation here.
pub fn validate(raw: &str) -> Result<ToolOutputImage, Reject> {
    // data:image/png;base64,<payload>
    let rest = raw.strip_prefix("data:").ok_or(Reject::NotDataUrl)?;
    let (header, payload) = rest.split_once(',').ok_or(Reject::NotDataUrl)?;
    // Header is `<mime>;base64`.
    let (mime, encoding) = header.split_once(';').ok_or(Reject::NotDataUrl)?;
    if encoding != "base64" {
        return Err(Reject::NotDataUrl);
    }
    if !matches!(mime, "image/png" | "image/jpeg" | "image/webp") {
        return Err(Reject::UnsupportedMime);
    }
    if payload.len() > MAX_ENCODED_BYTES {
        return Err(Reject::TooLargeEncoded);
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .map_err(|_| Reject::BadBase64)?;
    if bytes.len() > MAX_DECODED_BYTES {
        return Err(Reject::TooLargeDecoded);
    }
    if is_apng(&bytes) {
        return Err(Reject::Animated);
    }

    // Header-only: guess the format and read the dimensions without decoding
    // the pixels.
    let reader = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .map_err(|_| Reject::Undecodable)?;
    if reader.format() != image::ImageFormat::from_mime_type(mime) {
        return Err(Reject::MimeMismatch);
    }
    let (width, height) = reader.into_dimensions().map_err(|_| Reject::Undecodable)?;
    if width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(Reject::TooLargeDimensions { width, height });
    }
    // Bound the decoded surface, not just each axis.
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Reject::TooManyPixels { width, height });
    }

    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    // Re-emit a canonical data URL from the validated bytes so nothing the tool
    // wrote around the payload survives.
    let data_url = format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    );
    let meta = MediaMeta {
        mime: mime.to_owned(),
        encoded_bytes: u32::try_from(payload.len()).unwrap_or(u32::MAX),
        decoded_bytes: u32::try_from(bytes.len()).unwrap_or(u32::MAX),
        width,
        height,
        sha256,
    };
    Ok(ToolOutputImage { data_url, meta })
}

/// Validate and bound a tool result's images, mirroring the text clamp.
///
/// Caps the count at [`MAX_TOOL_IMAGES`] and validates each survivor; anything
/// rejected or over the count is dropped. When anything is dropped, returns an
/// in-band notice to append to the text output so the model knows.
pub fn validate_all(images: Vec<String>) -> (Vec<ToolOutputImage>, Option<String>) {
    let total = images.len();
    let mut kept = Vec::with_capacity(images.len().min(MAX_TOOL_IMAGES));
    let mut rejects: Vec<&'static str> = Vec::new();
    for image in images {
        if kept.len() == MAX_TOOL_IMAGES {
            rejects.push("over the image limit");
            continue;
        }
        match validate(&image) {
            Ok(valid) => kept.push(valid),
            Err(reject) => rejects.push(reject.reason()),
        }
    }
    if rejects.is_empty() {
        return (kept, None);
    }
    // Deduplicate reasons but keep it short; the model only needs to know
    // something was dropped and roughly why.
    rejects.sort_unstable();
    rejects.dedup();
    let notice = format!(
        "\n\nNote: {} of {} image(s) were dropped ({}).",
        total - kept.len(),
        total,
        rejects.join("; ")
    );
    (kept, Some(notice))
}

// Limit concurrent pixel buffers when a model requests several screenshots at once.
static SLOT: Semaphore = Semaphore::const_new(1);

/// Optional resizing for `read_image` before it builds a data URL.
///
/// Both previews and originals go through the same validation as other tool
/// images in [`crate::tools::media`].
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
    find_subslice(exif, &tag).is_some()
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

    // A 1x1 PNG.
    fn tiny_png_bytes() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([255, 0, 0, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    fn tiny_png_data_url() -> String {
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(tiny_png_bytes())
        )
    }

    #[test]
    fn valid_png_passes_and_reports_metadata() {
        let valid = validate(&tiny_png_data_url()).unwrap();
        assert_eq!(valid.meta.mime, "image/png");
        assert_eq!((valid.meta.width, valid.meta.height), (1, 1));
        assert_eq!(valid.meta.sha256.len(), 64);
        assert!(valid.data_url.starts_with("data:image/png;base64,"));
    }

    #[test]
    fn external_url_is_rejected() {
        assert_eq!(
            validate("https://evil.example/x.png"),
            Err(Reject::NotDataUrl)
        );
    }

    #[test]
    fn unsupported_mime_is_rejected() {
        let url = format!(
            "data:image/svg+xml;base64,{}",
            base64::engine::general_purpose::STANDARD.encode("<svg/>")
        );
        assert_eq!(validate(&url), Err(Reject::UnsupportedMime));
    }

    #[test]
    fn png_mime_with_non_png_bytes_is_a_mismatch() {
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode("not a png")
        );
        assert_eq!(validate(&url), Err(Reject::MimeMismatch));
    }

    #[test]
    fn too_many_pixels_is_rejected_even_within_per_axis_limits() {
        // 2001x2001 = ~4.004M px > MAX_PIXELS, each axis well under MAX_DIMENSION,
        // and a solid image compresses to a tiny PNG (so byte caps pass).
        let img = image::RgbaImage::from_pixel(2001, 2001, image::Rgba([9, 9, 9, 255]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&png)
        );
        assert!(matches!(validate(&url), Err(Reject::TooManyPixels { .. })));
    }

    #[test]
    fn animated_png_with_real_actl_chunk_is_rejected() {
        // Signature + a genuine acTL chunk (length-prefixed, before any IDAT).
        let mut bytes = PNG_SIGNATURE.to_vec();
        bytes.extend_from_slice(&8u32.to_be_bytes()); // chunk length
        bytes.extend_from_slice(b"acTL"); // chunk type
        bytes.extend_from_slice(&[0u8; 8]); // chunk data
        bytes.extend_from_slice(&[0u8; 4]); // CRC
        assert!(is_apng(&bytes));
    }

    #[test]
    fn static_png_with_actl_bytes_after_iend_is_not_animated() {
        // A valid static PNG with the literal bytes `acTL` appended after IEND
        // must NOT be flagged — chunk parsing stops at IEND, where a
        // whole-stream substring search would false-fire.
        let mut bytes = tiny_png_bytes();
        assert!(!is_apng(&bytes));
        bytes.extend_from_slice(b"acTL trailing junk");
        assert!(!is_apng(&bytes));
        // It still validates as a normal image.
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        );
        assert!(validate(&url).is_ok());
    }

    #[test]
    fn validate_all_drops_bad_and_keeps_good_with_a_notice() {
        let good = tiny_png_data_url();
        let (kept, notice) = validate_all(vec![good, "https://x/y.png".to_owned()]);
        assert_eq!(kept.len(), 1);
        assert!(notice.unwrap().contains("dropped"));
    }

    #[test]
    fn validate_all_caps_the_count() {
        let good = tiny_png_data_url();
        let many: Vec<String> = std::iter::repeat_n(good, MAX_TOOL_IMAGES + 2).collect();
        let (kept, notice) = validate_all(many);
        assert_eq!(kept.len(), MAX_TOOL_IMAGES);
        assert!(notice.is_some());
    }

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
            let start = find_subslice(&bytes, b"eXIf").unwrap() - 4;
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
