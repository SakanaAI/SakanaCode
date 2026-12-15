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
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::constants::tool::image::{
    MAX_DECODED_BYTES, MAX_DIMENSION, MAX_ENCODED_BYTES, MAX_PIXELS, MAX_TOOL_IMAGES,
};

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
}
