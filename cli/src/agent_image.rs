//! Images that the agent can open.
//!
//! The model gets the path of an image as text, and opens the file with the
//! `read_image` tool. `core` drops what the tool read when the image breaks one
//! of its rules, and the chat still shows the call as a success. So an image is
//! checked against the same rules here, before the composer shows a marker for
//! it.

use std::fmt;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use sakanacode_core::tools::media::{self, Reject};

/// The longest image that is checked. A longer one is refused for its length.
// This keeps a huge image from being encoded whole. It refuses no image that
// the agent can open: the limit of `core` is far below. The CLI cannot name
// that limit, `constants::tool::image::MAX_DECODED_BYTES`, because it is
// private to `core`.
const MAX_CHECKED_BYTES: usize = 32 * MIB;
const MIB: usize = 1024 * 1024;

/// A PNG that keeps the rules of `core` for what `read_image` returns.
#[derive(Clone)]
pub struct AgentImage {
    bytes: Vec<u8>,
    sha256: String,
}

impl fmt::Debug for AgentImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the bytes: there are millions, and what they show is private.
        f.debug_struct("AgentImage")
            .field("bytes", &self.bytes.len())
            .field("sha256", &self.sha256)
            .finish()
    }
}

impl AgentImage {
    /// Check that `bytes` are a PNG that the agent can open.
    ///
    /// The pixels are not decoded, so damage in them goes unnoticed.
    ///
    /// # Errors
    ///
    /// Why it cannot, for a notice to the user.
    pub fn new(bytes: Vec<u8>) -> Result<Self, String> {
        if bytes.len() > MAX_CHECKED_BYTES {
            return Err(too_large(bytes.len()));
        }
        let valid = media::validate(&format!("data:image/png;base64,{}", BASE64.encode(&bytes)))
            .map_err(|reject| match reject {
                Reject::MimeMismatch => "it is not a PNG image".to_owned(),
                Reject::TooLargeEncoded | Reject::TooLargeDecoded => too_large(bytes.len()),
                Reject::TooManyPixels { width, height } => {
                    format!("{width}x{height} is too many pixels")
                }
                Reject::TooLargeDimensions { width, height } => {
                    format!("{width}x{height} pixels is too wide or too high")
                }
                Reject::Animated => "it is an animated PNG".to_owned(),
                Reject::Undecodable => "it is damaged".to_owned(),
                // The other rules hold for a URL that is built here. `core` may
                // add one.
                _ => "its read_image tool refuses it".to_owned(),
            })?;
        Ok(Self {
            bytes,
            sha256: valid.meta.sha256,
        })
    }

    /// The bytes of the image, as its file holds them.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The SHA-256 of the bytes, in lowercase hex.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// The reason to refuse an image of `len` bytes for its size.
fn too_large(len: usize) -> String {
    format!("{:.1} MiB is too large", len as f64 / MIB as f64)
}

/// Images for tests across this crate.
#[cfg(test)]
pub(crate) mod fixture {
    use std::io::Write;

    /// A PNG of one pixel, with `tag` as its comment to tell it from others.
    pub(crate) fn png(tag: &str) -> Vec<u8> {
        png_with(1, 1, b"tEXt", format!("Comment\0{tag}").as_bytes())
    }

    /// A PNG of a few bytes that says it is `width` x `height` pixels large.
    pub(crate) fn png_sized(width: u32, height: u32) -> Vec<u8> {
        png_with(width, height, b"tEXt", b"Comment\0sized")
    }

    /// A PNG of one pixel that says it is an animation.
    pub(crate) fn animated_png() -> Vec<u8> {
        png_with(1, 1, b"acTL", &[0, 0, 0, 1, 0, 0, 0, 0])
    }

    /// A PNG with the data of one pixel, and `chunk` with `data` before it.
    fn png_with(width: u32, height: u32, chunk: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut pixel = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        // A row starts with its filter. Then red, green and blue.
        pixel.write_all(&[0, 255, 0, 0]).unwrap();
        let pixel = pixel.finish().unwrap();

        let mut header = [width.to_be_bytes(), height.to_be_bytes()].concat();
        // 8 bits a color, RGB, the only compression and filter methods there
        // are, and no interlacing.
        header.extend([8, 2, 0, 0, 0]);

        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        for (kind, data) in [
            (b"IHDR", &*header),
            (chunk, data),
            (b"IDAT", &*pixel),
            (b"IEND", &[]),
        ] {
            let mut crc = flate2::Crc::new();
            crc.update(kind);
            crc.update(data);
            png.extend((data.len() as u32).to_be_bytes());
            png.extend(kind);
            png.extend(data);
            png.extend(crc.sum().to_be_bytes());
        }
        png
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_png_is_taken_as_it_is() {
        for bytes in [fixture::png("a"), fixture::png_sized(2560, 1440)] {
            let image = AgentImage::new(bytes.clone()).unwrap();
            assert_eq!(image.bytes(), bytes);
        }
    }

    #[test]
    fn an_image_that_the_tool_refuses_is_refused_with_the_reason() {
        let mut large = fixture::png("a");
        large.resize(5 * MIB, 0);
        for (bytes, why) in [
            // A whole screen of a 14 inch MacBook Pro.
            (
                fixture::png_sized(3024, 1964),
                "3024x1964 is too many pixels",
            ),
            (
                fixture::png_sized(20_000, 10),
                "20000x10 pixels is too wide or too high",
            ),
            (large, "5.0 MiB is too large"),
            (fixture::animated_png(), "it is an animated PNG"),
            (fixture::png("a")[..20].to_vec(), "it is damaged"),
            (b"GIF89a".to_vec(), "it is not a PNG image"),
            (Vec::new(), "it is not a PNG image"),
        ] {
            assert_eq!(AgentImage::new(bytes).unwrap_err(), why);
        }
    }

    /// The length is told whether or not the data is a PNG.
    #[test]
    fn data_over_the_checked_length_is_refused_for_its_length() {
        for head in [&fixture::png("a")[..], b"no image"] {
            let mut bytes = head.to_vec();
            bytes.resize(33 * MIB, 0);
            assert_eq!(AgentImage::new(bytes).unwrap_err(), "33.0 MiB is too large");
        }
    }

    #[test]
    fn the_debug_form_tells_the_length_and_not_the_bytes() {
        let bytes = fixture::png(&"x".repeat(1000));
        let len = bytes.len().to_string();
        let shown = format!("{:?}", AgentImage::new(bytes).unwrap());
        assert!(shown.contains(&len) && shown.len() < 200, "{shown}");
    }
}
